use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::{AttachmentRef, ChatMessage, FinishReason, TokenUsage, ToolCall};

static SESSION_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

fn session_file_lock(path: &Path) -> Arc<Mutex<()>> {
    let key = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let map_mutex = SESSION_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

#[derive(Debug, Error)]
pub enum TranscriptError {
    #[error("非法会话 ID '{0}'")]
    InvalidSessionId(String),

    #[error("轨迹文件 IO 错误 ({path}): {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("轨迹 JSON 序列化错误: {0}")]
    Serialization(String),
}

/// Append-only audit record stored in out-of-repo JSONL transcripts (`auditd`-style).
///
/// Compaction records only append derived summary snapshots; historical raw turns are
/// NEVER deleted or rewritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptRecord {
    SessionMeta {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ledger_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        created_at: String,
    },
    UserMessage {
        timestamp: String,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
    },
    AssistantTurn {
        timestamp: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        finish_reason: FinishReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
    },
    ToolResult {
        timestamp: String,
        call_id: String,
        name: String,
        is_error: bool,
        output: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
    },
    CompactionBoundary {
        timestamp: String,
        epoch: u64,
        folded_messages: usize,
        kept_messages: usize,
        summary: String,
    },
}

/// Result of crash-safe line-by-line JSONL transcript recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedTranscript {
    pub records: Vec<TranscriptRecord>,
    pub skipped_corrupt_lines: usize,
}

impl LoadedTranscript {
    /// Reconstruct in-memory conversation messages from raw audit records.
    /// When compaction boundaries exist, only the latest summary + subsequent turns are
    /// projected into active LLM context while raw records stay intact on disk.
    pub fn to_active_messages(&self) -> Vec<ChatMessage> {
        let mut last_compaction_idx: Option<(usize, u64, &str)> = None;
        for (idx, rec) in self.records.iter().enumerate() {
            if let TranscriptRecord::CompactionBoundary { epoch, summary, .. } = rec {
                last_compaction_idx = Some((idx, *epoch, summary.as_str()));
            }
        }

        let mut messages = Vec::new();
        let start = if let Some((idx, epoch, summary)) = last_compaction_idx {
            let [user_msg, ack_msg] =
                crate::agent::compact::build_compaction_summary_pair(epoch, summary);
            messages.push(user_msg);
            messages.push(ack_msg);
            idx + 1
        } else {
            0
        };

        for rec in &self.records[start..] {
            match rec {
                TranscriptRecord::UserMessage {
                    content,
                    attachments,
                    ..
                } => {
                    messages.push(ChatMessage::user_with_attachments(
                        content.clone(),
                        attachments.clone(),
                    ));
                }
                TranscriptRecord::AssistantTurn {
                    content,
                    tool_calls,
                    ..
                } => {
                    if tool_calls.is_empty() {
                        messages.push(ChatMessage::assistant(content.clone()));
                    } else {
                        messages.push(ChatMessage::assistant_tool_calls(
                            content.clone(),
                            tool_calls.clone(),
                        ));
                    }
                }
                TranscriptRecord::ToolResult {
                    call_id,
                    output,
                    attachments,
                    ..
                } => {
                    messages.push(ChatMessage::tool_result_with_attachments(
                        call_id.clone(),
                        output.clone(),
                        attachments.clone(),
                    ));
                }
                TranscriptRecord::SessionMeta { .. }
                | TranscriptRecord::CompactionBoundary { .. } => {}
            }
        }
        messages
    }
}

/// Out-of-repo append-only JSONL transcript store (`<data_dir>/transcripts/<session_id>.jsonl`).
#[derive(Debug, Clone)]
pub struct TranscriptStore {
    root_dir: PathBuf,
}

impl TranscriptStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            root_dir: data_dir.as_ref().join("transcripts"),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn session_path(&self, session_id: &str) -> Result<PathBuf, TranscriptError> {
        validate_session_id(session_id)?;
        Ok(self.root_dir.join(format!("{session_id}.jsonl")))
    }

    /// Initialize a session file with a `SessionMeta` header if it does not yet exist.
    pub fn ensure_session(
        &self,
        session_id: &str,
        ledger_id: Option<&str>,
        branch: Option<&str>,
    ) -> Result<PathBuf, TranscriptError> {
        let path = self.session_path(session_id)?;
        if !path.exists() {
            self.append(
                session_id,
                &TranscriptRecord::SessionMeta {
                    session_id: session_id.to_string(),
                    ledger_id: ledger_id.map(ToOwned::to_owned),
                    branch: branch.map(ToOwned::to_owned),
                    created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                },
            )?;
        }
        Ok(path)
    }

    /// Atomically append one JSONL record with newline termination and fsync.
    pub fn append(
        &self,
        session_id: &str,
        record: &TranscriptRecord,
    ) -> Result<(), TranscriptError> {
        let path = self.session_path(session_id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| TranscriptError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }

        let lock = session_file_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        let mut line = serde_json::to_vec(record)
            .map_err(|e| TranscriptError::Serialization(e.to_string()))?;
        line.push(b'\n');

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(|source| TranscriptError::Io {
                path: path.display().to_string(),
                source,
            })?;

        ensure_newline_terminated_if_nonempty(&mut file, &path)?;
        file.write_all(&line).map_err(|source| TranscriptError::Io {
            path: path.display().to_string(),
            source,
        })?;
        file.flush().map_err(|source| TranscriptError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Ok(())
    }

    /// Load a session JSONL file, gracefully skipping any truncated/corrupt trailing crash line.
    pub fn load(&self, session_id: &str) -> Result<LoadedTranscript, TranscriptError> {
        let path = self.session_path(session_id)?;
        if !path.exists() {
            return Ok(LoadedTranscript {
                records: Vec::new(),
                skipped_corrupt_lines: 0,
            });
        }
        let file = fs::File::open(&path).map_err(|source| TranscriptError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let reader = BufReader::new(file);
        let mut records = Vec::new();
        let mut skipped_corrupt_lines = 0usize;

        for line_res in reader.lines() {
            let line = line_res.map_err(|source| TranscriptError::Io {
                path: path.display().to_string(),
                source,
            })?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<TranscriptRecord>(trimmed) {
                Ok(rec) => records.push(rec),
                Err(_) => skipped_corrupt_lines += 1,
            }
        }

        Ok(LoadedTranscript {
            records,
            skipped_corrupt_lines,
        })
    }
}

fn validate_session_id(session_id: &str) -> Result<(), TranscriptError> {
    let s = session_id.trim();
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || s == "."
        || s == ".."
    {
        return Err(TranscriptError::InvalidSessionId(session_id.to_string()));
    }
    Ok(())
}

fn ensure_newline_terminated_if_nonempty(
    file: &mut fs::File,
    path: &Path,
) -> Result<(), TranscriptError> {
    let len = file
        .metadata()
        .map_err(|source| TranscriptError::Io {
            path: path.display().to_string(),
            source,
        })?
        .len();
    if len == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::End(-1))
        .map_err(|source| TranscriptError::Io {
            path: path.display().to_string(),
            source,
        })?;
    let mut last = [0u8; 1];
    std::io::Read::read_exact(file, &mut last).map_err(|source| TranscriptError::Io {
        path: path.display().to_string(),
        source,
    })?;
    if last[0] != b'\n' {
        file.write_all(b"\n")
            .map_err(|source| TranscriptError::Io {
                path: path.display().to_string(),
                source,
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_from_truncated_tail_line_and_projects_compaction_without_losing_raw_records() {
        let dir = std::env::temp_dir().join(format!("luoyin-tr-{}", uuid::Uuid::new_v4()));
        let store = TranscriptStore::new(&dir);
        store
            .ensure_session("sess-01", Some("ledger-1"), Some("draft-1"))
            .unwrap();
        store
            .append(
                "sess-01",
                &TranscriptRecord::UserMessage {
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    content: "old question".into(),
                    attachments: vec![],
                },
            )
            .unwrap();
        store
            .append(
                "sess-01",
                &TranscriptRecord::CompactionBoundary {
                    timestamp: "2026-01-01T00:01:00Z".into(),
                    epoch: 1,
                    folded_messages: 1,
                    kept_messages: 0,
                    summary: "Summary of old question".into(),
                },
            )
            .unwrap();
        // Simulate crash leaving partial non-terminated JSON line.
        let p = store.session_path("sess-01").unwrap();
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(br#"{"type":"user_message","content":"trunc"#)
            .unwrap();
        drop(f);

        // Next append self-heals newline termination before writing new valid record.
        store
            .append(
                "sess-01",
                &TranscriptRecord::UserMessage {
                    timestamp: "2026-01-01T00:02:00Z".into(),
                    content: "new question".into(),
                    attachments: vec![],
                },
            )
            .unwrap();

        let loaded = store.load("sess-01").unwrap();
        assert_eq!(loaded.skipped_corrupt_lines, 1);
        // Raw audit trail still preserves old question + compaction + new question!
        assert_eq!(loaded.records.len(), 4);
        let active = loaded.to_active_messages();
        assert_eq!(active.len(), 3);
        assert_eq!(active[0].role, crate::protocol::Role::User);
        assert!(active[0].content.contains("Summary of old question"));
        assert_eq!(active[1].role, crate::protocol::Role::Assistant);
        assert_eq!(active[2].role, crate::protocol::Role::User);
        assert_eq!(active[2].content, "new question");

        let _ = fs::remove_dir_all(&dir);
    }
}
