//! `luoyin-cli`: BusyBox-grade minimal reference userspace shell (`luoyin`) for exercising
//! and verifying the full `luoyin` lifecycle ("draft -> verify -> human seal -> dual timeline").
//!
//! Intentionally stays thin and headless: zero product UI, zero interactive TUI/REPL bloat,
//! and zero domain-specific assumptions.

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use luoyin_daemon::{
    ChatTurnInput, CliProviderKind, DaemonConfig, DaemonEngine, DaemonError, MergeBranchInput,
    SaveProposalInput, ServeArgs, build_provider_from_spec, run_serve,
};
use luoyin_ledger::{CheckSpec, LedgerError};
use luoyin_runtime::StreamEvent;
use serde_json::{Value, json};

// Stable CLI exit codes (single source of truth).
pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_CONFIG_OR_USAGE: u8 = 2;
pub const EXIT_VERIFICATION_FAILED: u8 = 3;
pub const EXIT_UNVERIFIED_ACK_REQUIRED: u8 = 4;
pub const EXIT_CONFLICT: u8 = 5;
pub const EXIT_NOT_FOUND: u8 = 6;
pub const EXIT_POLICY_DENIED: u8 = 7;
pub const EXIT_INTERRUPTED: u8 = 130;

/// Map any [`DaemonError`] to a deterministic CLI exit code.
pub fn exit_code_for_error(err: &DaemonError) -> u8 {
    match err {
        DaemonError::DataDirNotConfigured
        | DaemonError::SourceDirNotConfigured
        | DaemonError::InvalidInput { .. }
        | DaemonError::ProviderBuild(_) => EXIT_CONFIG_OR_USAGE,
        DaemonError::NotFound { .. } => EXIT_NOT_FOUND,
        DaemonError::Conflict { .. } => EXIT_CONFLICT,
        DaemonError::Ledger(lerr) => match lerr {
            LedgerError::VerificationFailed(_) => EXIT_VERIFICATION_FAILED,
            LedgerError::UnverifiedRequiresAcknowledgement(_) => EXIT_UNVERIFIED_ACK_REQUIRED,
            LedgerError::PolicyDenied(_) => EXIT_POLICY_DENIED,
            LedgerError::BranchNotFound(_) | LedgerError::RefNotFound(_) => EXIT_NOT_FOUND,
            LedgerError::BranchAlreadyExists(_)
            | LedgerError::MainHistoryRewritten { .. }
            | LedgerError::ReferenceOutOfDate { .. }
            | LedgerError::BranchHeadDrifted { .. }
            | LedgerError::MainHeadDrifted { .. }
            | LedgerError::MergeConflict(_)
            | LedgerError::CaseCollision { .. }
            | LedgerError::LockPermissionDenied { .. }
            | LedgerError::LockAlreadyExists { .. } => EXIT_CONFLICT,
            LedgerError::ProtectedMainBranch(_)
            | LedgerError::InvalidRefName(_)
            | LedgerError::InvalidPath(_)
            | LedgerError::InvalidTrailer(_)
            | LedgerError::InvalidCorrectionTarget(_)
            | LedgerError::MissingMergeBase(_)
            | LedgerError::InvalidConfig(_) => EXIT_CONFIG_OR_USAGE,
            LedgerError::Serialization(_) | LedgerError::Io(_) | LedgerError::Git { .. } => {
                EXIT_ERROR
            }
        },
        DaemonError::Transcript(luoyin_runtime::TranscriptError::InvalidSessionId(_)) => {
            EXIT_CONFIG_OR_USAGE
        }
        DaemonError::Attachment(luoyin_runtime::AttachmentError::NotFound(_)) => EXIT_NOT_FOUND,
        DaemonError::Attachment(
            luoyin_runtime::AttachmentError::InvalidId(_)
            | luoyin_runtime::AttachmentError::TooLarge { .. },
        ) => EXIT_CONFIG_OR_USAGE,
        DaemonError::Transcript(_) | DaemonError::Attachment(_) | DaemonError::Io(_) => EXIT_ERROR,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TimelineViewArg {
    Both,
    Event,
    Posting,
}

#[derive(Debug, Parser)]
#[command(
    name = "luoyin",
    version,
    about = "BusyBox-grade minimal reference CLI for the luoyin fact-ledger and cognitive kernel"
)]
pub struct Cli {
    /// Out-of-repo data directory storing ledgers/, transcripts/, attachments/, plugins/, OPERATOR.md.
    #[arg(long, env = "LUOYIN_DATA_DIR", global = true)]
    pub data_dir: Option<PathBuf>,

    /// Read-only source directory for deterministic `verify_quote` and source inspection.
    #[arg(long, env = "LUOYIN_SOURCE_DIR", global = true)]
    pub source_dir: Option<PathBuf>,

    /// Upstream LLM protocol (or `mock` for offline verification).
    #[arg(
        long,
        env = "LUOYIN_PROVIDER",
        value_enum,
        default_value_t = CliProviderKind::Mock,
        global = true
    )]
    pub provider: CliProviderKind,

    /// Upstream model identifier.
    #[arg(long, env = "LUOYIN_MODEL", global = true)]
    pub model: Option<String>,

    /// Upstream API base URL.
    #[arg(long, env = "LUOYIN_BASE_URL", global = true)]
    pub base_url: Option<String>,

    /// Upstream API key.
    #[arg(long, env = "LUOYIN_API_KEY", global = true)]
    pub api_key: Option<String>,

    /// Emit machine-readable JSON to stdout.
    #[arg(long, global = true, default_value_t = false)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Inspect read-only workspace status without creating directories.
    Status,

    /// Manage fact ledgers (list, create, show, timeline, export, verify-note).
    Ledger {
        #[command(subcommand)]
        action: LedgerAction,
    },

    /// Manage Ring 3 working branches (list, create, delete, files, write, diff, propose).
    Branch {
        #[command(subcommand)]
        action: BranchAction,
    },

    /// Dry-run in-memory merge preview and deterministic verification on a working branch.
    Review {
        #[arg(long)]
        ledger: String,
        #[arg(long)]
        branch: String,
        /// Skip persisting `refs/notes/verify` (strictly zero disk writes).
        #[arg(long, default_value_t = false)]
        no_verify: bool,
    },

    /// Ring 0 human confirm-and-merge onto `refs/heads/main` via `MainGate`.
    Merge {
        #[arg(long)]
        ledger: String,
        #[arg(long)]
        branch: String,
        /// Posting kind (`entry`, `estimate-change`, or `correction`).
        #[arg(long)]
        kind: String,
        /// Business occurrence timestamp (RFC 3339 / ISO-8601).
        #[arg(long)]
        occurred_at: String,
        /// Commit subject line.
        #[arg(long)]
        subject: String,
        /// Optional multi-line body.
        #[arg(long)]
        body: Option<String>,
        /// Target main-chain commit OID when `--kind correction`.
        #[arg(long)]
        corrects_commit: Option<String>,
        /// Human confirmer identifier (defaults to current OS username).
        #[arg(long)]
        confirmed_by: Option<String>,
        /// Optional out-of-repo JSONL session reference.
        #[arg(long)]
        session_ref: Option<String>,
        /// Optional downstream `X-<Distro>-<Field>=<Value>` extension trailer (repeatable).
        #[arg(long = "trailer")]
        trailers: Vec<String>,
        /// Explicitly acknowledge `UNVERIFIED` yellow-light findings.
        #[arg(long, default_value_t = false)]
        ack_unverified: bool,
        /// Retain the working branch ref after sealing onto `main`.
        #[arg(long, default_value_t = false)]
        keep_branch: bool,
        /// Optional explicit CAS expected branch HEAD OID.
        #[arg(long)]
        expected_branch_head: Option<String>,
        /// Optional explicit CAS expected main HEAD OID.
        #[arg(long)]
        expected_main_head: Option<String>,
    },

    /// Inspect read-only verifiable source files.
    Source {
        #[command(subcommand)]
        action: SourceAction,
    },

    /// Execute one non-interactive cognitive chat turn (Ring 3 drafting / tool check).
    Chat {
        /// Prompt message sent to the runtime.
        message: String,
        #[arg(long)]
        ledger: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        session: Option<String>,
        /// Emit raw NDJSON `StreamEvent` lines as they stream.
        #[arg(long, default_value_t = false)]
        stream_json: bool,
        /// Disable runtime tools for this turn.
        #[arg(long, default_value_t = false)]
        no_tools: bool,
    },

    /// Delegate to `luoyin-daemon` headless HTTP/SSE server (`serve --port 0`).
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
}

#[derive(Debug, Subcommand)]
pub enum LedgerAction {
    /// List all ledgers under `<data_dir>/ledgers/`.
    List,
    /// Initialize a new fact ledger repository.
    Create { name: String },
    /// Show ledger details, branches, and `main` first-parent history.
    Show { ledger_id: String },
    /// Project dual timelines (`event` by Occurred-At, `posting` by Confirmed-At, or `both`).
    Timeline {
        ledger_id: String,
        #[arg(long, value_enum, default_value_t = TimelineViewArg::Both)]
        view: TimelineViewArg,
    },
    /// Export `refs/heads/main` snapshot as Markdown.
    Export { ledger_id: String },
    /// Read the authoritative `VerifyReport` attached to a commit under `refs/notes/verify`.
    VerifyNote {
        ledger_id: String,
        commit_oid: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum BranchAction {
    /// List branches in a ledger.
    List {
        #[arg(long)]
        ledger: String,
    },
    /// Create a new non-`main` working branch.
    Create {
        #[arg(long)]
        ledger: String,
        name: String,
    },
    /// Delete a non-`main` working branch.
    Delete {
        #[arg(long)]
        ledger: String,
        name: String,
    },
    /// List and inspect files on a branch (or read-only `main`).
    Files {
        #[arg(long)]
        ledger: String,
        branch: String,
    },
    /// Upsert or delete a file on a Ring 3 working branch.
    Write {
        #[arg(long)]
        ledger: String,
        #[arg(long)]
        branch: String,
        #[arg(long)]
        path: String,
        #[arg(long, conflicts_with_all = ["file", "delete"])]
        content: Option<String>,
        #[arg(long, conflicts_with_all = ["content", "delete"])]
        file: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        delete: bool,
        #[arg(long)]
        message: Option<String>,
    },
    /// Inspect structured diff of a working branch against `main`.
    Diff {
        #[arg(long)]
        ledger: String,
        #[arg(long)]
        branch: String,
    },
    /// Save or update a merge-proposal draft (`.git/proposals/`) with deterministic `CheckSpec` claims.
    Propose {
        #[arg(long)]
        ledger: String,
        #[arg(long)]
        branch: String,
        #[arg(long)]
        kind: String,
        #[arg(long)]
        occurred_at: String,
        #[arg(long)]
        summary: String,
        #[arg(long)]
        corrects_commit: Option<String>,
        /// Path to a JSON file containing `Vec<CheckSpec>`.
        #[arg(long, conflicts_with = "claims_json")]
        claims_file: Option<PathBuf>,
        /// Inline JSON array string representing `Vec<CheckSpec>`.
        #[arg(long, conflicts_with = "claims_file")]
        claims_json: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SourceAction {
    /// List verifiable plain-text source files under `--source-dir`.
    List,
    /// Read 1-based line range and live SHA-256 of a read-only source file.
    Read {
        rel_path: String,
        #[arg(long)]
        start_line: Option<usize>,
        #[arg(long)]
        end_line: Option<usize>,
    },
}

/// Entrypoint driving the parsed [`Cli`] command and returning a stable [`ExitCode`].
pub async fn run_cli(cli: Cli) -> ExitCode {
    let json_mode = cli.json;

    if let Commands::Serve { host, port } = cli.command {
        let args = ServeArgs {
            host,
            port,
            data_dir: cli.data_dir,
            source_dir: cli.source_dir,
            provider: cli.provider,
            model: cli.model,
            base_url: cli.base_url,
            api_key: cli.api_key,
            max_tokens: None,
            reasoning_effort: None,
            role_header: None,
            operator_file: None,
            no_operator_file: false,
            actor_name: None,
            actor_email: None,
            enable_plugin_author: false,
        };
        let cfg = match args.into_daemon_config() {
            Ok(c) => c,
            Err(err) => return emit_usage_error(&err, json_mode),
        };
        return match run_serve(cfg).await {
            Ok(()) => ExitCode::from(EXIT_OK),
            Err(err) => {
                eprintln!("{err}");
                ExitCode::from(EXIT_ERROR)
            }
        };
    }

    let cfg = match build_daemon_config(&cli) {
        Ok(c) => c,
        Err(err) => return emit_usage_error(&err, json_mode),
    };
    let provider = match build_provider_from_spec(&cfg.provider) {
        Ok(p) => p,
        Err(err) => return emit_daemon_error(&err, json_mode),
    };
    let engine = DaemonEngine::new(cfg, provider);

    match cli.command {
        Commands::Serve { .. } => unreachable!("handled above"),

        Commands::Status => {
            let status = engine.workspace_status();
            if json_mode {
                emit_json(&json!(status));
            } else {
                println!(
                    "luoyin abi={} mcp_enabled={} data_dir={} source_dir={} ledgers={} plugins={}",
                    status.abi_version,
                    status.mcp_enabled,
                    status.data_dir_configured,
                    status.source_dir_configured,
                    status.ledger_count,
                    status.plugins.len()
                );
            }
            ExitCode::from(EXIT_OK)
        }

        Commands::Ledger { action } => handle_ledger(&engine, action, json_mode),

        Commands::Branch { action } => handle_branch(&engine, action, json_mode),

        Commands::Review {
            ledger,
            branch,
            no_verify,
        } => match engine.preview_branch(&ledger, &branch, !no_verify) {
            Ok(p) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "preview": p }));
                } else {
                    let status = p
                        .report
                        .as_ref()
                        .map(|r| r.summary_trailer())
                        .unwrap_or_else(|| "NONE".to_string());
                    println!(
                        "branch={} main={} branch_head={} conflicts={} diffs={} verify={}",
                        p.preview.branch_name,
                        &p.preview.main_head[..8.min(p.preview.main_head.len())],
                        &p.preview.branch_head[..8.min(p.preview.branch_head.len())],
                        p.preview.has_conflicts,
                        p.preview.diffs.len(),
                        status
                    );
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        Commands::Merge {
            ledger,
            branch,
            kind,
            occurred_at,
            subject,
            body,
            corrects_commit,
            confirmed_by,
            session_ref,
            trailers,
            ack_unverified,
            keep_branch,
            expected_branch_head,
            expected_main_head,
        } => {
            let extra_trailers = match parse_extra_trailers(&trailers) {
                Ok(t) => t,
                Err(msg) => return emit_usage_error(&msg, json_mode),
            };
            let (exp_branch, exp_main) = match (expected_branch_head, expected_main_head) {
                (Some(b), Some(m)) => (b, m),
                (b_opt, m_opt) => {
                    let (_, repo) = match engine.find_ledger_repo(&ledger) {
                        Ok(r) => r,
                        Err(err) => return emit_daemon_error(&err, json_mode),
                    };
                    let b = match b_opt {
                        Some(v) => v,
                        None => match repo.branch_handle(&branch).and_then(|h| h.head_oid()) {
                            Ok(oid) => oid.to_string(),
                            Err(err) => return emit_daemon_error(&err.into(), json_mode),
                        },
                    };
                    let m = match m_opt {
                        Some(v) => v,
                        None => match repo.main_head_oid() {
                            Ok(oid) => oid.to_string(),
                            Err(err) => return emit_daemon_error(&err.into(), json_mode),
                        },
                    };
                    (b, m)
                }
            };

            let input = MergeBranchInput {
                expected_branch_head: exp_branch,
                expected_main_head: exp_main,
                kind,
                occurred_at,
                corrects_commit,
                subject,
                body,
                confirmed_by,
                session_ref,
                extra_trailers,
                acknowledge_unverified: ack_unverified,
                delete_branch: !keep_branch,
            };
            match engine.confirm_and_merge_branch(&ledger, &branch, input) {
                Ok(outcome) => {
                    if json_mode {
                        emit_json(&json!({ "ok": true, "outcome": outcome }));
                    } else {
                        println!(
                            "sealed main={} prev={} branch_oid={} deleted={} verify={}",
                            outcome.merge_commit_oid,
                            outcome.previous_main_oid,
                            outcome.merged_branch_oid,
                            outcome.branch_deleted,
                            outcome.report.summary_trailer()
                        );
                    }
                    ExitCode::from(EXIT_OK)
                }
                Err(err) => emit_daemon_error(&err, json_mode),
            }
        }

        Commands::Source { action } => handle_source(&engine, action, json_mode),

        Commands::Chat {
            message,
            ledger,
            branch,
            session,
            stream_json,
            no_tools,
        } => {
            engine.reload_mcp().await;
            let code = handle_chat(
                &engine,
                ChatTurnInput {
                    message,
                    ledger_id: ledger,
                    branch,
                    session_id: session,
                    enable_tools: if no_tools { Some(false) } else { None },
                    attachments: Vec::new(),
                    reasoning_effort: None,
                },
                json_mode,
                stream_json,
            )
            .await;
            engine.shutdown_mcp().await;
            code
        }
    }
}

fn handle_ledger(engine: &DaemonEngine, action: LedgerAction, json_mode: bool) -> ExitCode {
    match action {
        LedgerAction::List => match engine.list_ledgers() {
            Ok(ledgers) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "ledgers": ledgers }));
                } else if ledgers.is_empty() {
                    println!("(no ledgers)");
                } else {
                    for l in ledgers {
                        println!(
                            "{}  {}  main={}  branches={}",
                            l.ledger_id,
                            l.name,
                            &l.main_head[..8.min(l.main_head.len())],
                            l.branch_count
                        );
                    }
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        LedgerAction::Create { name } => match engine.create_ledger(&name) {
            Ok(ledger) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "ledger": ledger }));
                } else {
                    println!(
                        "created ledger {} ({}) main={}",
                        ledger.ledger_id, ledger.name, ledger.main_head
                    );
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        LedgerAction::Show { ledger_id } => match engine.get_ledger_detail(&ledger_id, 50) {
            Ok(detail) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "ledger": detail }));
                } else {
                    println!(
                        "ledger={} name={} main={} branches={} commits={}",
                        detail.ledger_id,
                        detail.name,
                        detail.main_head,
                        detail.branches.len(),
                        detail.main_history.len()
                    );
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        LedgerAction::Timeline { ledger_id, view } => match engine.get_dual_timeline(&ledger_id) {
            Ok(dual) => {
                if json_mode {
                    let payload = match view {
                        TimelineViewArg::Both => json!({
                            "ok": true,
                            "ledger_id": dual.ledger_id,
                            "event_timeline": dual.event_timeline,
                            "posting_timeline": dual.posting_timeline,
                        }),
                        TimelineViewArg::Event => json!({
                            "ok": true,
                            "ledger_id": dual.ledger_id,
                            "view": "event",
                            "entries": dual.event_timeline,
                        }),
                        TimelineViewArg::Posting => json!({
                            "ok": true,
                            "ledger_id": dual.ledger_id,
                            "view": "posting",
                            "entries": dual.posting_timeline,
                        }),
                    };
                    emit_json(&payload);
                } else {
                    if matches!(view, TimelineViewArg::Both | TimelineViewArg::Event) {
                        println!("== Event Timeline (Occurred-At) ==");
                        for e in &dual.event_timeline {
                            println!(
                                "{} [{}] occurred={} confirmed={} effective={} {}",
                                &e.commit_oid[..8.min(e.commit_oid.len())],
                                e.kind.as_str(),
                                e.occurred_at,
                                e.confirmed_at,
                                e.effective,
                                e.subject
                            );
                        }
                    }
                    if matches!(view, TimelineViewArg::Both | TimelineViewArg::Posting) {
                        println!("== Posting Timeline (Confirmed-At) ==");
                        for e in &dual.posting_timeline {
                            println!(
                                "{} [{}] confirmed={} occurred={} effective={} {}",
                                &e.commit_oid[..8.min(e.commit_oid.len())],
                                e.kind.as_str(),
                                e.confirmed_at,
                                e.occurred_at,
                                e.effective,
                                e.subject
                            );
                        }
                    }
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        LedgerAction::Export { ledger_id } => match engine.export_main_markdown(&ledger_id) {
            Ok(export) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "export": export }));
                } else {
                    print!("{}", export.markdown);
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        LedgerAction::VerifyNote {
            ledger_id,
            commit_oid,
        } => match engine.read_verify_note(&ledger_id, &commit_oid) {
            Ok(report) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "commit_oid": commit_oid, "report": report }));
                } else {
                    println!(
                        "commit={} summary={} sha256={}",
                        commit_oid,
                        report.summary_trailer(),
                        report.report_sha256
                    );
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },
    }
}

fn handle_branch(engine: &DaemonEngine, action: BranchAction, json_mode: bool) -> ExitCode {
    match action {
        BranchAction::List { ledger } => match engine.list_branches(&ledger) {
            Ok(branches) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "branches": branches }));
                } else {
                    for b in branches {
                        println!(
                            "{}  {}  main={}",
                            b.name,
                            &b.head_oid[..8.min(b.head_oid.len())],
                            b.is_main
                        );
                    }
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        BranchAction::Create { ledger, name } => match engine.create_branch(&ledger, &name) {
            Ok(branch) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "branch": branch }));
                } else {
                    println!("created branch {} @ {}", branch.name, branch.head_oid);
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        BranchAction::Delete { ledger, name } => match engine.delete_branch(&ledger, &name) {
            Ok(deleted) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "branch": deleted, "deleted": true }));
                } else {
                    println!("deleted branch {deleted}");
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        BranchAction::Files { ledger, branch } => match engine.get_branch_files(&ledger, &branch) {
            Ok(snap) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "snapshot": snap }));
                } else {
                    println!(
                        "branch={} head={} read_only={} files={}",
                        snap.branch,
                        &snap.head_oid[..8.min(snap.head_oid.len())],
                        snap.read_only,
                        snap.files.len()
                    );
                    for f in &snap.files {
                        println!("  {} ({} bytes)", f.path, f.bytes);
                    }
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        BranchAction::Write {
            ledger,
            branch,
            path,
            content,
            file,
            delete,
            message,
        } => {
            let resolved_content = if delete {
                None
            } else if let Some(c) = content {
                Some(c)
            } else if let Some(local_path) = file {
                match fs::read_to_string(&local_path) {
                    Ok(text) => Some(text),
                    Err(err) => {
                        return emit_usage_error(
                            &format!("读取本地文件 '{}' 失败: {err}", local_path.display()),
                            json_mode,
                        );
                    }
                }
            } else {
                return emit_usage_error(
                    "必须提供 `--content`、`--file` 或 `--delete` 之一",
                    json_mode,
                );
            };

            match engine.write_branch_file(
                &ledger,
                &branch,
                &path,
                resolved_content,
                delete,
                message,
            ) {
                Ok(new_head_oid) => {
                    if json_mode {
                        emit_json(&json!({
                            "ok": true,
                            "branch": branch,
                            "new_head_oid": new_head_oid,
                        }));
                    } else {
                        println!("updated {branch} -> {new_head_oid}");
                    }
                    ExitCode::from(EXIT_OK)
                }
                Err(err) => emit_daemon_error(&err, json_mode),
            }
        }

        BranchAction::Diff { ledger, branch } => match engine.branch_diff(&ledger, &branch) {
            Ok(diff) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "diff": diff }));
                } else {
                    println!(
                        "branch={} main={} head={} diffs={} proposal_stale={}",
                        diff.branch,
                        &diff.main_head[..8.min(diff.main_head.len())],
                        &diff.branch_head[..8.min(diff.branch_head.len())],
                        diff.diffs.len(),
                        diff.proposal_stale
                    );
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        BranchAction::Propose {
            ledger,
            branch,
            kind,
            occurred_at,
            summary,
            corrects_commit,
            claims_file,
            claims_json,
        } => {
            let claims: Vec<CheckSpec> = if let Some(path) = claims_file {
                let raw = match fs::read_to_string(&path) {
                    Ok(s) => s,
                    Err(err) => {
                        return emit_usage_error(
                            &format!("读取 claims 文件 '{}' 失败: {err}", path.display()),
                            json_mode,
                        );
                    }
                };
                match serde_json::from_str(&raw) {
                    Ok(c) => c,
                    Err(err) => {
                        return emit_usage_error(
                            &format!("解析 claims JSON 失败: {err}"),
                            json_mode,
                        );
                    }
                }
            } else if let Some(raw) = claims_json {
                match serde_json::from_str(&raw) {
                    Ok(c) => c,
                    Err(err) => {
                        return emit_usage_error(
                            &format!("解析 --claims-json 失败: {err}"),
                            json_mode,
                        );
                    }
                }
            } else {
                Vec::new()
            };

            match engine.save_proposal_draft(
                &ledger,
                &branch,
                SaveProposalInput {
                    kind,
                    occurred_at,
                    corrects_commit,
                    summary,
                    claims,
                },
            ) {
                Ok(draft) => {
                    if json_mode {
                        emit_json(&json!({ "ok": true, "proposal_draft": draft }));
                    } else {
                        println!(
                            "saved proposal for {branch} @ {} ({} claims)",
                            draft.declared_at_head,
                            draft.claims.len()
                        );
                    }
                    ExitCode::from(EXIT_OK)
                }
                Err(err) => emit_daemon_error(&err, json_mode),
            }
        }
    }
}

fn handle_source(engine: &DaemonEngine, action: SourceAction, json_mode: bool) -> ExitCode {
    match action {
        SourceAction::List => match engine.list_sources() {
            Ok(res) => {
                if json_mode {
                    emit_json(&json!(res));
                } else if !res.configured {
                    println!("(no source directory configured)");
                } else {
                    for f in &res.files {
                        println!("{f}");
                    }
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },

        SourceAction::Read {
            rel_path,
            start_line,
            end_line,
        } => match engine.get_source_context(&rel_path, start_line, end_line) {
            Ok(res) => {
                if json_mode {
                    emit_json(&json!({ "ok": true, "source": res }));
                } else {
                    println!("# {} (sha256: {})", res.rel_path, res.sha256);
                    for line in &res.lines {
                        println!("{:>4}: {}", line.line_number, line.text);
                    }
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => emit_daemon_error(&err, json_mode),
        },
    }
}

async fn handle_chat(
    engine: &std::sync::Arc<DaemonEngine>,
    input: ChatTurnInput,
    json_mode: bool,
    stream_json: bool,
) -> ExitCode {
    let mut started = match engine.start_chat_turn(input) {
        Ok(s) => s,
        Err(err) => return emit_daemon_error(&err, json_mode),
    };

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut finish_reason = None;
    let mut terminal_error: Option<String> = None;
    let mut interrupted = false;

    while let Some(ev) = started.rx.recv().await {
        if stream_json
            && let Ok(line) = serde_json::to_string(&ev)
        {
            println!("{line}");
            let _ = io::stdout().flush();
        }
        match ev {
            StreamEvent::ContentDelta { text } => {
                if !json_mode && !stream_json {
                    print!("{text}");
                    let _ = io::stdout().flush();
                }
                content.push_str(&text);
            }
            StreamEvent::ReasoningDelta { text } => {
                reasoning.push_str(&text);
            }
            StreamEvent::Done { finish_reason: fr } => {
                finish_reason = Some(fr);
                break;
            }
            StreamEvent::Interrupted { .. } => {
                interrupted = true;
                break;
            }
            StreamEvent::Error { message } => {
                terminal_error = Some(message);
                break;
            }
            _ => {}
        }
    }

    if let Some(err_msg) = terminal_error {
        if json_mode && !stream_json {
            emit_json(&json!({
                "ok": false,
                "session_id": started.session_id,
                "error": err_msg,
            }));
        } else if !stream_json {
            eprintln!("\n错误: {err_msg}");
        }
        return ExitCode::from(EXIT_ERROR);
    }

    if interrupted {
        return ExitCode::from(EXIT_INTERRUPTED);
    }

    if json_mode && !stream_json {
        emit_json(&json!({
            "ok": true,
            "session_id": started.session_id,
            "content": content,
            "reasoning": if reasoning.is_empty() { Value::Null } else { json!(reasoning) },
            "finish_reason": finish_reason,
        }));
    } else if !stream_json {
        println!();
    }

    ExitCode::from(EXIT_OK)
}

fn build_daemon_config(cli: &Cli) -> Result<DaemonConfig, String> {
    let args = ServeArgs {
        host: "127.0.0.1".to_string(),
        port: 0,
        data_dir: cli.data_dir.clone(),
        source_dir: cli.source_dir.clone(),
        provider: cli.provider,
        model: cli.model.clone(),
        base_url: cli.base_url.clone(),
        api_key: cli.api_key.clone(),
        max_tokens: None,
        reasoning_effort: None,
        role_header: None,
        operator_file: None,
        no_operator_file: false,
        actor_name: None,
        actor_email: None,
        enable_plugin_author: false,
    };
    args.into_daemon_config()
}

fn parse_extra_trailers(raw: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let Some((k, v)) = item.split_once('=') else {
            return Err(format!(
                "无效的 --trailer '{item}'：格式必须为 KEY=VALUE（例如 X-Distro-Ticket=T-1）"
            ));
        };
        out.push((k.trim().to_string(), v.trim().to_string()));
    }
    Ok(out)
}

fn emit_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

fn emit_usage_error(msg: &str, json_mode: bool) -> ExitCode {
    if json_mode {
        emit_json(&json!({
            "ok": false,
            "code": "usage_error",
            "error": msg,
        }));
    } else {
        eprintln!("参数错误: {msg}");
    }
    ExitCode::from(EXIT_CONFIG_OR_USAGE)
}

fn emit_daemon_error(err: &DaemonError, json_mode: bool) -> ExitCode {
    let (_, code) = err.classify();
    let exit_code = exit_code_for_error(err);
    if json_mode {
        let payload = match err {
            DaemonError::Ledger(LedgerError::VerificationFailed(report)) => json!({
                "ok": false,
                "code": code,
                "error": err.to_string(),
                "report": report,
            }),
            DaemonError::Ledger(LedgerError::UnverifiedRequiresAcknowledgement(report)) => json!({
                "ok": false,
                "code": code,
                "error": err.to_string(),
                "report": report,
            }),
            _ => json!({
                "ok": false,
                "code": code,
                "error": err.to_string(),
            }),
        };
        emit_json(&payload);
    } else {
        eprintln!("错误 [{code}]: {err}");
    }
    ExitCode::from(exit_code)
}
