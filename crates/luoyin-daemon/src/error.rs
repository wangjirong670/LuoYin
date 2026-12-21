use axum::http::StatusCode;
use luoyin_ledger::LedgerError;
use luoyin_runtime::{AttachmentError, TranscriptError};
use thiserror::Error;

/// Unified error type for Layer 3 `luoyin-daemon` operations.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("未配置 --data-dir 数据目录，无法访问账本、会话轨迹或附件存储")]
    DataDirNotConfigured,

    #[error("未配置 --source-dir 或任何只读源挂载目录")]
    SourceDirNotConfigured,

    #[error("{message}")]
    InvalidInput { code: &'static str, message: String },

    #[error("{message}")]
    NotFound { code: &'static str, message: String },

    #[error("{message}")]
    Conflict { code: &'static str, message: String },

    #[error(transparent)]
    Ledger(#[from] LedgerError),

    #[error(transparent)]
    Transcript(#[from] TranscriptError),

    #[error(transparent)]
    Attachment(#[from] AttachmentError),

    #[error("构建 Provider 失败：{0}")]
    ProviderBuild(String),

    #[error("IO 错误：{0}")]
    Io(String),
}

impl DaemonError {
    /// Single source of truth mapping a [`DaemonError`] to `(HTTP status, stable error code)`.
    pub fn classify(&self) -> (StatusCode, &'static str) {
        use StatusCode as S;
        match self {
            Self::DataDirNotConfigured => (S::SERVICE_UNAVAILABLE, "data_dir_not_configured"),
            Self::SourceDirNotConfigured => (S::SERVICE_UNAVAILABLE, "source_dir_not_configured"),
            Self::InvalidInput { code, .. } => (S::BAD_REQUEST, *code),
            Self::NotFound { code, .. } => (S::NOT_FOUND, *code),
            Self::Conflict { code, .. } => (S::CONFLICT, *code),
            Self::Ledger(err) => match err {
                LedgerError::VerificationFailed(_) => {
                    (S::UNPROCESSABLE_ENTITY, "verification_failed_blocked")
                }
                LedgerError::UnverifiedRequiresAcknowledgement(_) => {
                    (S::PRECONDITION_REQUIRED, "unverified_requires_ack")
                }
                LedgerError::PolicyDenied(_) => (S::FORBIDDEN, "policy_denied"),
                LedgerError::BranchNotFound(_) | LedgerError::RefNotFound(_) => {
                    (S::NOT_FOUND, "not_found")
                }
                LedgerError::MainHistoryRewritten { .. } => {
                    (S::CONFLICT, "main_history_rewritten")
                }
                LedgerError::BranchAlreadyExists(_)
                | LedgerError::ReferenceOutOfDate { .. }
                | LedgerError::BranchHeadDrifted { .. }
                | LedgerError::MainHeadDrifted { .. }
                | LedgerError::MergeConflict(_)
                | LedgerError::CaseCollision { .. } => (S::CONFLICT, "conflict"),
                LedgerError::ProtectedMainBranch(_)
                | LedgerError::InvalidRefName(_)
                | LedgerError::InvalidPath(_)
                | LedgerError::InvalidTrailer(_)
                | LedgerError::InvalidCorrectionTarget(_)
                | LedgerError::MissingMergeBase(_)
                | LedgerError::InvalidConfig(_) => (S::BAD_REQUEST, "bad_request"),
                LedgerError::LockPermissionDenied { .. } | LedgerError::LockAlreadyExists { .. } => {
                    (S::LOCKED, "lock_conflict")
                }
                LedgerError::Serialization(_) | LedgerError::Io(_) | LedgerError::Git { .. } => {
                    (S::INTERNAL_SERVER_ERROR, "internal_error")
                }
            },
            Self::Transcript(err) => match err {
                TranscriptError::InvalidSessionId(_) => (S::BAD_REQUEST, "invalid_session_id"),
                TranscriptError::Io { .. } | TranscriptError::Serialization(_) => {
                    (S::INTERNAL_SERVER_ERROR, "transcript_error")
                }
            },
            Self::Attachment(err) => match err {
                AttachmentError::TooLarge { .. } => (S::PAYLOAD_TOO_LARGE, "attachment_too_large"),
                AttachmentError::NotFound(_) => (S::NOT_FOUND, "attachment_not_found"),
                AttachmentError::InvalidId(_) => (S::BAD_REQUEST, "invalid_attachment_id"),
                AttachmentError::Io(_) => (S::INTERNAL_SERVER_ERROR, "attachment_io_error"),
            },
            Self::ProviderBuild(_) => (S::BAD_REQUEST, "provider_build_failed"),
            Self::Io(_) => (S::INTERNAL_SERVER_ERROR, "io_error"),
        }
    }
}
