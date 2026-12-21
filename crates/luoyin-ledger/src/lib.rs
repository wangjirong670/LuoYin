//! `luoyin-ledger`: Layer 0+1 deterministic fact ledger, three-light verification gate,
//! built-in physical axiom drivers, and Kernel extension slots (`CheckEvaluator`, `GatePolicy`).
//!
//! Hard invariant: strictly synchronous and deterministic — zero LLM clients, zero `tokio` or
//! async runtime, and zero networking stack dependencies.

pub mod abi;
pub mod branch;
pub mod calc;
pub mod date_diff;
pub mod error;
pub mod main_gate;
pub mod notes;
pub mod policy;
pub mod repo;
pub mod source;
mod text_search;
pub mod timeline;
pub mod trailers;
pub mod verify;

pub use abi::{
    ActorIdentity, CONFIG_KEY_LAST_KNOWN_MAIN, CONFIG_KEY_LEDGER_ID, CONFIG_SECTION_LEDGER,
    DEFAULT_ACTOR_EMAIL, DEFAULT_ACTOR_NAME, DEFAULT_LOCK_TIMEOUT_MS, KERNEL_ABI_VERSION,
    LedgerId, MAIN_REF_NAME, PROPOSALS_DIR_NAME, VERIFY_NOTES_REF,
};
pub use branch::{
    BranchFileOp, BranchHandle, MergeProposalDraft, TreeFileEntry,
    check_case_insensitive_collision, validate_repo_relative_path, validate_working_branch_name,
};
pub use calc::{CalcEvalResult, evaluate_calc_expression};
pub use date_diff::{DateDiffEvalResult, evaluate_date_diff, parse_gregorian_date};
pub use error::LedgerError;
pub use main_gate::{
    ConfirmMergeOutcome, ConfirmMergeRequest, DiffChangeKind, FileDiffEntry, MainGate, MergePreview,
};
pub use policy::{GatePolicy, GatePolicyContext, NoopPolicy, PolicyChain};
pub use repo::{
    BranchDiffAgainstMain, BranchInfo, LedgerRepo, MainCommitSummary, MainMonotonicityStatus,
    StaleLockFile, inspect_stale_locks, isolated_open_options,
};
pub use source::decode::{DecodeError, DecodedText, decode_source_bytes};
pub use source::quote::{QuoteMismatchHint, QuoteVerification, verify_quote};
pub use source::search::{
    SEARCH_SOURCE_MAX_BYTES, SearchError, SearchMatch, SearchOptions, SearchResult, search_source,
};
pub use source::{
    DecodedSourceFile, READ_SOURCE_MAX_BYTES, READ_SOURCE_MAX_LINES, ReadLinesResult,
    ResolvedSourcePath, SourceError, SourceLine, SourceRoot, validate_mount_alias,
};
pub use timeline::{TimelineEntry, project_event_timeline, project_posting_timeline};
pub use trailers::{
    ParsedPostingTrailers, PostingKind, PostingMetadata, TRAILER_CONFIRMED_AT,
    TRAILER_CONFIRMED_BY, TRAILER_CORRECTS_COMMIT, TRAILER_OCCURRED_AT, TRAILER_POSTING_KIND,
    TRAILER_SESSION_REF, TRAILER_VERIFIED_REPORT_SHA256, TRAILER_VERIFIED_SUMMARY,
    format_commit_message_with_trailers, parse_posting_trailers, validate_extension_trailer_key,
    verify_trailers_round_trip,
};
pub use verify::{
    CheckEvaluator, CheckKind, CheckResult, CheckSpec, CheckStatus, CompositeCheckEvaluator,
    CustomCheckHandler, LiveSourceSha256, UnverifiedFallbackEvaluator, VerifyReport,
    compute_file_sha256, resolve_safe_source_path,
};
