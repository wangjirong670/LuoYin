use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::LedgerError;
use crate::repo::MainCommitSummary;
use crate::trailers::PostingKind;

/// One posting commit projected onto a read-only ledger timeline (dual-timeline capable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEntry {
    pub commit_oid: String,
    pub subject: String,
    pub kind: PostingKind,
    pub occurred_at: String,
    pub confirmed_at: String,
    pub confirmed_by: String,
    pub verified_summary: String,
    pub effective: bool,
    pub corrected_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrects_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_trailers: Vec<(String, String)>,
}

struct ProjectedEntry {
    sort_key: DateTime<Utc>,
    chain_index: usize,
    entry: TimelineEntry,
}

/// Project `main`'s first-parent posting history (newest-first) in ascending business-event time
/// (`Occurred-At`). Equal instants retain old-to-new `main` first-parent chain order.
///
/// Corrections only mark their direct target; no transitive restoration is invented.
/// `X-<Distro>-*` extension trailers are preserved verbatim without affecting projection order.
pub fn project_event_timeline(
    history_newest_first: &[MainCommitSummary],
) -> Result<Vec<TimelineEntry>, LedgerError> {
    project_by_axis(history_newest_first, TimelineAxis::EventOccurredAt)
}

/// Project `main`'s first-parent posting history (newest-first) in ascending human posting time
/// (`Confirmed-At`). Equal instants retain old-to-new `main` first-parent chain order.
pub fn project_posting_timeline(
    history_newest_first: &[MainCommitSummary],
) -> Result<Vec<TimelineEntry>, LedgerError> {
    project_by_axis(history_newest_first, TimelineAxis::PostingConfirmedAt)
}

#[derive(Clone, Copy)]
enum TimelineAxis {
    EventOccurredAt,
    PostingConfirmedAt,
}

fn project_by_axis(
    history_newest_first: &[MainCommitSummary],
    axis: TimelineAxis,
) -> Result<Vec<TimelineEntry>, LedgerError> {
    let mut corrected_by: HashMap<String, Vec<String>> = HashMap::new();
    for item in history_newest_first.iter().rev() {
        let Some(trailers) = item.trailers.as_ref() else {
            continue;
        };
        if let Some(target) = trailers.corrects_commit.as_deref() {
            corrected_by
                .entry(oid_key(target))
                .or_default()
                .push(item.commit_oid.clone());
        }
    }

    let mut projected = Vec::new();
    let mut chain_index = 0usize;
    for item in history_newest_first.iter().rev() {
        let Some(trailers) = item.trailers.as_ref() else {
            continue;
        };
        let sort_key = match axis {
            TimelineAxis::EventOccurredAt => {
                timestamp_or_date_sort_key(&trailers.occurred_at).ok_or_else(|| {
                    LedgerError::InvalidTrailer(format!(
                        "事件时间线投影无法解析提交 {} 的 Occurred-At '{}'（需 RFC3339 或 YYYY-MM-DD）",
                        item.commit_oid, trailers.occurred_at
                    ))
                })?
            }
            TimelineAxis::PostingConfirmedAt => DateTime::parse_from_rfc3339(
                trailers.confirmed_at.trim(),
            )
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| {
                LedgerError::InvalidTrailer(format!(
                    "过账时间线投影无法解析提交 {} 的 Confirmed-At '{}'（需 RFC3339）",
                    item.commit_oid, trailers.confirmed_at
                ))
            })?,
        };
        let direct_corrections = corrected_by
            .get(&oid_key(&item.commit_oid))
            .cloned()
            .unwrap_or_default();
        projected.push(ProjectedEntry {
            sort_key,
            chain_index,
            entry: TimelineEntry {
                commit_oid: item.commit_oid.clone(),
                subject: item.subject.clone(),
                kind: trailers.kind,
                occurred_at: trailers.occurred_at.clone(),
                confirmed_at: trailers.confirmed_at.clone(),
                confirmed_by: trailers.confirmed_by.clone(),
                verified_summary: trailers.verified_summary.clone(),
                effective: direct_corrections.is_empty(),
                corrected_by: direct_corrections,
                corrects_commit: trailers.corrects_commit.clone(),
                extra_trailers: trailers.extra_trailers.clone(),
            },
        });
        chain_index += 1;
    }

    projected.sort_by(|left, right| {
        left.sort_key
            .cmp(&right.sort_key)
            .then_with(|| left.chain_index.cmp(&right.chain_index))
    });
    Ok(projected.into_iter().map(|item| item.entry).collect())
}

fn timestamp_or_date_sort_key(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(instant) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(instant.with_timezone(&Utc));
    }
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .ok()
        .map(|date| date.and_time(NaiveTime::MIN).and_utc())
}

fn oid_key(raw: &str) -> String {
    let trimmed = raw.trim();
    gix::ObjectId::from_hex(trimmed.as_bytes())
        .map(|oid| oid.to_string())
        .unwrap_or_else(|_| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trailers::ParsedPostingTrailers;

    fn oid(ch: char) -> String {
        ch.to_string().repeat(40)
    }

    fn posting(
        oid: String,
        subject: &str,
        kind: PostingKind,
        occurred_at: &str,
        confirmed_at: &str,
        corrects: Option<String>,
    ) -> MainCommitSummary {
        MainCommitSummary {
            commit_oid: oid,
            parent_oids: vec![],
            subject: subject.into(),
            raw_message: subject.into(),
            trailers: Some(ParsedPostingTrailers {
                kind,
                occurred_at: occurred_at.into(),
                corrects_commit: corrects,
                confirmed_by: "reviewer".into(),
                confirmed_at: confirmed_at.into(),
                verified_summary: "PASS (pass=1, unverified=0, fail=0)".into(),
                verified_report_sha256: "b".repeat(64),
                session_ref: None,
                extra_trailers: vec![("X-Distro-Ref".into(), "R1".into())],
            }),
        }
    }

    #[test]
    fn projects_event_and_posting_timelines_independently_with_direct_corrections() {
        let c1 = oid('1');
        let c2 = oid('2');
        let c3 = oid('3');
        // Newest first in main history: c3 (correction of c1) -> c2 (earlier business date!) -> c1
        let history = vec![
            posting(
                c3.clone(),
                "Correct entry 1",
                PostingKind::Correction,
                "2026-03-05",
                "2026-03-06T12:00:00Z",
                Some(c1.clone()),
            ),
            posting(
                c2.clone(),
                "Backfilled earlier event",
                PostingKind::Entry,
                "2026-03-01",
                "2026-03-06T10:00:00Z",
                None,
            ),
            posting(
                c1.clone(),
                "Initial event",
                PostingKind::Entry,
                "2026-03-03",
                "2026-03-04T09:00:00Z",
                None,
            ),
        ];

        let event_tl = project_event_timeline(&history).unwrap();
        let event_oids: Vec<&str> = event_tl.iter().map(|e| e.commit_oid.as_str()).collect();
        assert_eq!(event_oids, vec![c2.as_str(), c1.as_str(), c3.as_str()]);
        assert!(!event_tl[1].effective);
        assert_eq!(event_tl[1].corrected_by, vec![c3.clone()]);
        assert!(event_tl[0].effective);
        assert!(event_tl[2].effective);

        let posting_tl = project_posting_timeline(&history).unwrap();
        let posting_oids: Vec<&str> = posting_tl.iter().map(|e| e.commit_oid.as_str()).collect();
        assert_eq!(posting_oids, vec![c1.as_str(), c2.as_str(), c3.as_str()]);
        assert!(!posting_tl[0].effective);
        assert_eq!(posting_tl[0].extra_trailers, vec![("X-Distro-Ref".into(), "R1".into())]);
    }
}
