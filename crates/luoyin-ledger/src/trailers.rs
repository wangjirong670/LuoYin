use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate};
use gix::bstr::ByteSlice;
use gix::objs::commit::MessageRef;
use serde::{Deserialize, Serialize};

use crate::error::LedgerError;

pub const TRAILER_POSTING_KIND: &str = "Posting-Kind";
pub const TRAILER_OCCURRED_AT: &str = "Occurred-At";
pub const TRAILER_CORRECTS_COMMIT: &str = "Corrects-Commit";
pub const TRAILER_CONFIRMED_BY: &str = "Confirmed-By";
pub const TRAILER_CONFIRMED_AT: &str = "Confirmed-At";
pub const TRAILER_VERIFIED_SUMMARY: &str = "Verified-Summary";
pub const TRAILER_VERIFIED_REPORT_SHA256: &str = "Verified-Report-Sha256";
pub const TRAILER_SESSION_REF: &str = "Session-Ref";

/// Accounting three-way posting classification frozen in `INVARIANTS.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PostingKind {
    Entry,
    EstimateChange,
    Correction,
}

impl PostingKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Entry => "entry",
            Self::EstimateChange => "estimate-change",
            Self::Correction => "correction",
        }
    }
}

impl fmt::Display for PostingKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PostingKind {
    type Err = LedgerError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "entry" => Ok(Self::Entry),
            "estimate-change" => Ok(Self::EstimateChange),
            "correction" => Ok(Self::Correction),
            other => Err(LedgerError::InvalidTrailer(format!(
                "不支持的 Posting-Kind '{other}'（允许 entry | estimate-change | correction）"
            ))),
        }
    }
}

/// Complete metadata serialized as Git commit trailers during `MainGate` merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostingMetadata {
    pub kind: PostingKind,
    pub occurred_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrects_commit: Option<String>,
    pub confirmed_by: String,
    pub confirmed_at: String,
    pub verified_summary: String,
    pub verified_report_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
    /// Downstream distribution extension trailers (`X-<Distro>-<Field>`).
    /// Validated for single-line safety and round-tripped verbatim without semantic interpretation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_trailers: Vec<(String, String)>,
}

/// Parsed posting trailers extracted from an existing commit message via `gix_object`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedPostingTrailers {
    pub kind: PostingKind,
    pub occurred_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrects_commit: Option<String>,
    pub confirmed_by: String,
    pub confirmed_at: String,
    pub verified_summary: String,
    pub verified_report_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_trailers: Vec<(String, String)>,
}

impl PostingMetadata {
    /// Validate all core and `X-<Distro>-*` extension trailers before building a commit message.
    pub fn validate(&self) -> Result<(), LedgerError> {
        validate_iso_timestamp_or_date(TRAILER_OCCURRED_AT, &self.occurred_at)?;
        validate_rfc3339(TRAILER_CONFIRMED_AT, &self.confirmed_at)?;
        validate_single_line_nonempty(TRAILER_CONFIRMED_BY, &self.confirmed_by)?;
        validate_single_line_nonempty(TRAILER_VERIFIED_SUMMARY, &self.verified_summary)?;
        validate_sha256_hex(TRAILER_VERIFIED_REPORT_SHA256, &self.verified_report_sha256)?;

        if let Some(session_ref) = &self.session_ref {
            validate_single_line_nonempty(TRAILER_SESSION_REF, session_ref)?;
        }

        match (self.kind, &self.corrects_commit) {
            (PostingKind::Correction, None) => {
                return Err(LedgerError::InvalidTrailer(
                    "correction 红字冲正过账必须填写 Corrects-Commit".into(),
                ));
            }
            (PostingKind::Correction, Some(hex)) => {
                validate_single_line_nonempty(TRAILER_CORRECTS_COMMIT, hex)?;
                gix::ObjectId::from_hex(hex.trim().as_bytes()).map_err(|e| {
                    LedgerError::InvalidTrailer(format!(
                        "Corrects-Commit '{hex}' 不是合法提交 SHA: {e}"
                    ))
                })?;
            }
            (_, Some(_)) => {
                return Err(LedgerError::InvalidTrailer(format!(
                    "仅 correction 过账允许填写 Corrects-Commit（当前为 {}）",
                    self.kind
                )));
            }
            (_, None) => {}
        }

        for (key, value) in &self.extra_trailers {
            validate_extension_trailer_key(key)?;
            validate_single_line_nonempty(key, value)?;
        }

        Ok(())
    }

    fn expected_pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![
            (
                TRAILER_POSTING_KIND.to_string(),
                self.kind.as_str().to_string(),
            ),
            (
                TRAILER_OCCURRED_AT.to_string(),
                self.occurred_at.trim().to_string(),
            ),
        ];
        if let Some(corrects) = &self.corrects_commit {
            pairs.push((
                TRAILER_CORRECTS_COMMIT.to_string(),
                corrects.trim().to_string(),
            ));
        }
        pairs.push((
            TRAILER_CONFIRMED_BY.to_string(),
            self.confirmed_by.trim().to_string(),
        ));
        pairs.push((
            TRAILER_CONFIRMED_AT.to_string(),
            self.confirmed_at.trim().to_string(),
        ));
        pairs.push((
            TRAILER_VERIFIED_SUMMARY.to_string(),
            self.verified_summary.trim().to_string(),
        ));
        pairs.push((
            TRAILER_VERIFIED_REPORT_SHA256.to_string(),
            self.verified_report_sha256.trim().to_string(),
        ));
        if let Some(session_ref) = &self.session_ref {
            pairs.push((
                TRAILER_SESSION_REF.to_string(),
                session_ref.trim().to_string(),
            ));
        }
        for (key, value) in &self.extra_trailers {
            pairs.push((key.clone(), value.trim().to_string()));
        }
        pairs
    }
}

/// Validate that `key` conforms to the `X-<Distro>-<Field>` extension trailer contract.
pub fn validate_extension_trailer_key(key: &str) -> Result<(), LedgerError> {
    let Some(rest) = key.strip_prefix("X-") else {
        return Err(LedgerError::InvalidTrailer(format!(
            "扩展 Trailer 键名 '{key}' 必须以 'X-<Distro>-<Field>' 开头"
        )));
    };
    let segments: Vec<&str> = rest.split('-').collect();
    if segments.len() < 2
        || segments
            .iter()
            .any(|seg| seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(LedgerError::InvalidTrailer(format!(
            "扩展 Trailer 键名 '{key}' 非法（要求 X-<Distro>-<Field>，仅允许 ASCII 字母、数字和单连字符）"
        )));
    }
    Ok(())
}

/// Format a commit message with trailing metadata and verify it round-trips via `gix_object`.
pub fn format_commit_message_with_trailers(
    subject: &str,
    body: Option<&str>,
    meta: &PostingMetadata,
) -> Result<String, LedgerError> {
    let subject = subject.trim();
    if subject.is_empty() || subject.contains(['\r', '\n']) {
        return Err(LedgerError::InvalidTrailer(
            "提交摘要不能为空且不能包含换行符".into(),
        ));
    }
    meta.validate()?;

    let mut message = String::new();
    message.push_str(subject);
    message.push_str("\n\n");

    if let Some(body) = body {
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            message.push_str(trimmed);
            message.push_str("\n\n");
        }
    }

    let expected_pairs = meta.expected_pairs();
    for (token, value) in &expected_pairs {
        message.push_str(token);
        message.push_str(": ");
        message.push_str(value);
        message.push('\n');
    }

    verify_trailers_round_trip(&message, &expected_pairs)?;
    Ok(message)
}

/// Verify using `gix_object::commit::MessageRef` that every serialized trailer parses back intact.
pub fn verify_trailers_round_trip(
    raw_message: &str,
    expected_pairs: &[(String, String)],
) -> Result<(), LedgerError> {
    let msg_ref = MessageRef::from_bytes(raw_message.as_bytes());
    let body = msg_ref.body().ok_or_else(|| {
        LedgerError::InvalidTrailer("Trailers round-trip 校验失败：提交正文为空".into())
    })?;
    let parsed: Vec<(String, String)> = body
        .trailers()
        .map(|t| {
            let token = t
                .token
                .to_str()
                .map_err(|_| LedgerError::InvalidTrailer("Trailer key 非合法 UTF-8".into()))?
                .to_string();
            let value = t
                .value
                .to_str()
                .map_err(|_| LedgerError::InvalidTrailer("Trailer value 非合法 UTF-8".into()))?
                .to_string();
            Ok((token, value))
        })
        .collect::<Result<Vec<_>, LedgerError>>()?;

    if parsed.len() != expected_pairs.len() {
        return Err(LedgerError::InvalidTrailer(format!(
            "Trailers round-trip 数量不匹配：预期 {} 条，解析到 {} 条",
            expected_pairs.len(),
            parsed.len()
        )));
    }

    for ((exp_k, exp_v), (got_k, got_v)) in expected_pairs.iter().zip(parsed.iter()) {
        if exp_k != got_k || exp_v != got_v {
            return Err(LedgerError::InvalidTrailer(format!(
                "Trailers round-trip 内容不一致：预期 ({exp_k}: {exp_v})，解析到 ({got_k}: {got_v})"
            )));
        }
    }
    Ok(())
}

/// Parse posting trailers from raw commit message bytes via `gix_object`.
///
/// Returns `Ok(None)` if the commit has no `Posting-Kind` trailer (e.g. initial root commit).
pub fn parse_posting_trailers(
    raw_message: &[u8],
) -> Result<Option<ParsedPostingTrailers>, LedgerError> {
    let msg_ref = MessageRef::from_bytes(raw_message);
    let Some(body) = msg_ref.body() else {
        return Ok(None);
    };

    let mut kind: Option<String> = None;
    let mut occurred_at: Option<String> = None;
    let mut corrects_commit: Option<String> = None;
    let mut confirmed_by: Option<String> = None;
    let mut confirmed_at: Option<String> = None;
    let mut verified_summary: Option<String> = None;
    let mut verified_report_sha256: Option<String> = None;
    let mut session_ref: Option<String> = None;
    let mut extra_trailers: Vec<(String, String)> = Vec::new();

    for trailer in body.trailers() {
        let token = trailer
            .token
            .to_str()
            .map_err(|_| LedgerError::InvalidTrailer("Trailer key 非合法 UTF-8".into()))?;
        let value = trailer
            .value
            .to_str()
            .map_err(|_| LedgerError::InvalidTrailer("Trailer value 非合法 UTF-8".into()))?
            .to_string();

        match token {
            TRAILER_POSTING_KIND => kind = Some(value),
            TRAILER_OCCURRED_AT => occurred_at = Some(value),
            TRAILER_CORRECTS_COMMIT => corrects_commit = Some(value),
            TRAILER_CONFIRMED_BY => confirmed_by = Some(value),
            TRAILER_CONFIRMED_AT => confirmed_at = Some(value),
            TRAILER_VERIFIED_SUMMARY => verified_summary = Some(value),
            TRAILER_VERIFIED_REPORT_SHA256 => verified_report_sha256 = Some(value),
            TRAILER_SESSION_REF => session_ref = Some(value),
            other if other.starts_with("X-") => {
                extra_trailers.push((other.to_string(), value));
            }
            _ => {}
        }
    }

    let Some(kind_str) = kind else {
        return Ok(None);
    };

    let kind = PostingKind::from_str(&kind_str)?;
    let require = |opt: Option<String>, key: &str| -> Result<String, LedgerError> {
        opt.ok_or_else(|| LedgerError::InvalidTrailer(format!("提交缺少必需 Trailer '{key}'")))
    };

    Ok(Some(ParsedPostingTrailers {
        kind,
        occurred_at: require(occurred_at, TRAILER_OCCURRED_AT)?,
        corrects_commit,
        confirmed_by: require(confirmed_by, TRAILER_CONFIRMED_BY)?,
        confirmed_at: require(confirmed_at, TRAILER_CONFIRMED_AT)?,
        verified_summary: require(verified_summary, TRAILER_VERIFIED_SUMMARY)?,
        verified_report_sha256: require(verified_report_sha256, TRAILER_VERIFIED_REPORT_SHA256)?,
        session_ref,
        extra_trailers,
    }))
}

fn validate_single_line_nonempty(field: &str, value: &str) -> Result<(), LedgerError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(LedgerError::InvalidTrailer(format!("{field} 不能为空")));
    }
    if value.chars().any(|c| c.is_control()) {
        return Err(LedgerError::InvalidTrailer(format!(
            "{field} 不能包含控制字符或换行符"
        )));
    }
    Ok(())
}

fn validate_sha256_hex(field: &str, value: &str) -> Result<(), LedgerError> {
    validate_single_line_nonempty(field, value)?;
    let trimmed = value.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(LedgerError::InvalidTrailer(format!(
            "{field} 必须为 64 位小写十六进制 SHA-256（当前='{trimmed}'）"
        )));
    }
    Ok(())
}

fn validate_rfc3339(field: &str, value: &str) -> Result<(), LedgerError> {
    validate_single_line_nonempty(field, value)?;
    DateTime::parse_from_rfc3339(value.trim()).map_err(|e| {
        LedgerError::InvalidTrailer(format!("{field} '{value}' 不是合法 RFC3339 时间戳: {e}"))
    })?;
    Ok(())
}

fn validate_iso_timestamp_or_date(field: &str, value: &str) -> Result<(), LedgerError> {
    validate_single_line_nonempty(field, value)?;
    let trimmed = value.trim();
    if DateTime::parse_from_rfc3339(trimmed).is_ok()
        || NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_ok()
    {
        return Ok(());
    }
    Err(LedgerError::InvalidTrailer(format!(
        "{field} '{value}' 必须为 ISO-8601 时间戳（RFC3339）或 YYYY-MM-DD 日期"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta() -> PostingMetadata {
        PostingMetadata {
            kind: PostingKind::Entry,
            occurred_at: "2026-04-01".into(),
            corrects_commit: None,
            confirmed_by: "reviewer-1".into(),
            confirmed_at: "2026-04-02T09:00:00Z".into(),
            verified_summary: "PASS (pass=2, unverified=0, fail=0)".into(),
            verified_report_sha256: "a".repeat(64),
            session_ref: Some("sess-001".into()),
            extra_trailers: vec![
                ("X-Audit-Ticket".into(), "AUD-2026-88".into()),
                ("X-Audit-Cosigner".into(), "reviewer-2".into()),
            ],
        }
    }

    #[test]
    fn round_trips_core_and_distro_extension_trailers() {
        let meta = sample_meta();
        let msg = format_commit_message_with_trailers(
            "Record quarterly ledger entry",
            Some("Verified against primary documents."),
            &meta,
        )
        .unwrap();
        let parsed = parse_posting_trailers(msg.as_bytes()).unwrap().unwrap();
        assert_eq!(parsed.kind, PostingKind::Entry);
        assert_eq!(parsed.occurred_at, "2026-04-01");
        assert_eq!(parsed.session_ref.as_deref(), Some("sess-001"));
        assert_eq!(parsed.extra_trailers, meta.extra_trailers);
    }

    #[test]
    fn rejects_invalid_extension_keys_and_multiline_injection() {
        let mut bad_key = sample_meta();
        bad_key.extra_trailers = vec![("Custom-Key".into(), "v".into())];
        assert!(bad_key.validate().is_err());

        let mut single_seg = sample_meta();
        single_seg.extra_trailers = vec![("X-OnlyOne".into(), "v".into())];
        assert!(single_seg.validate().is_err());

        let mut multiline = sample_meta();
        multiline.extra_trailers = vec![("X-Distro-Tag".into(), "ok\nPosting-Kind: entry".into())];
        assert!(multiline.validate().is_err());
    }
}
