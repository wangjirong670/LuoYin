use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};

use luoyin_ledger::{
    ActorIdentity, CheckKind, CheckResult, CheckSpec, CheckStatus, CompositeCheckEvaluator,
    ConfirmMergeRequest, GatePolicy, GatePolicyContext, LedgerError, LedgerRepo,
    MainMonotonicityStatus,
    PolicyChain, PostingKind, SearchOptions, SourceRoot, UnverifiedFallbackEvaluator, VerifyReport,
    compute_file_sha256, isolated_open_options, notes, search_source,
};
use serde_json::json;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "luoyin-ledger-test-{tag}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_git(repo_dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo_dir)
        .args(args)
        .output()
        .expect("git binary must be available for ABI verification");
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn collect_object_files(git_dir: &Path) -> BTreeSet<PathBuf> {
    fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.insert(p);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(&git_dir.join("objects"), &mut out);
    out
}

#[test]
fn ten_year_on_disk_abi_is_readable_and_verifiable_by_native_git() {
    let repo_tmp = TempDir::new("abi-repo");
    let src_tmp = TempDir::new("abi-src");
    fs::write(
        src_tmp.path().join("charter.txt"),
        "Line 1\nSection 4: maximum variance is 2.5%\nLine 3\n",
    )
    .unwrap();

    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    assert_eq!(
        run_git(repo_tmp.path(), &["config", "--local", "--get", "ledger.id"]),
        repo.ledger_id().as_hyphenated_string()
    );
    let initial_main = repo.main_head_oid().unwrap();
    assert_eq!(
        run_git(
            repo_tmp.path(),
            &["config", "--local", "--get", "ledger.lastKnownMain"]
        ),
        initial_main.to_string()
    );
    assert_eq!(
        run_git(repo_tmp.path(), &["log", "-1", "--format=%ae", "main"]),
        "ledger@localhost"
    );

    let branch = repo.create_branch("draft-abi", initial_main).unwrap();
    let h1 = branch
        .write_file(
            initial_main,
            "记录/条文核对.md",
            "依据条款核对结果：最大偏差 2.5%。\n",
            "draft entry",
        )
        .unwrap();

    let claims = vec![
        CheckSpec::VerifyQuote {
            id: "q1".into(),
            rel_path: "charter.txt".into(),
            quote: "Section 4: maximum variance is 2.5%".into(),
            expected_sha256: None,
        },
        CheckSpec::Calc {
            id: "c1".into(),
            expression: "2.5 * 4".into(),
            expected_result: Some("10".into()),
            precision: Some(1),
        },
        CheckSpec::DateDiff {
            id: "d1".into(),
            occurred_at: "2026-05-01".into(),
            reference_date: "2026-05-10".into(),
            window_days: Some(14),
            window_range: None,
            expected_elapsed_days: Some(9),
        },
    ];
    branch
        .save_merge_proposal_draft(
            PostingKind::Entry,
            "2026-05-01",
            None,
            "Record verified variance check",
            h1.to_string(),
            claims,
        )
        .unwrap();
    assert!(repo.git_dir().join("proposals").is_dir());
    // Business working tree stays completely clean (pure ODB writes + `.git/proposals/`).
    assert!(fs::read_dir(repo_tmp.path())
        .unwrap()
        .filter_map(Result::ok)
        .all(|e| e.file_name() == ".git"));

    let source_root = SourceRoot::new(src_tmp.path()).unwrap();
    let evaluator = CompositeCheckEvaluator::new(Some(source_root.clone()));
    let gate = repo.main_gate();

    let custom_actor = ActorIdentity::new("Audit Distro", "audit@distro.example").unwrap();
    let req = ConfirmMergeRequest::new(
        "draft-abi",
        h1,
        initial_main,
        PostingKind::Entry,
        "2026-05-01",
        "human-reviewer-01",
        "Record verified variance check",
    )
    .with_session_ref("session-2026-05-10-001")
    .with_extra_trailer("X-Audit-Ticket", "TKT-9001")
    .with_extra_trailer("X-Audit-Cosigner", "reviewer-02")
    .with_actor(custom_actor);

    let outcome = gate
        .confirm_and_merge(req, &evaluator, Some(&source_root))
        .unwrap();
    assert_eq!(outcome.report.overall_status, CheckStatus::Pass);
    assert!(outcome.branch_deleted);
    assert!(outcome.report.verify_digest_integrity());

    // Verify dual-parent commit via native git.
    let parents_line = run_git(
        repo_tmp.path(),
        &["rev-list", "--parents", "-n", "1", "main"],
    );
    let parts: Vec<&str> = parents_line.split_whitespace().collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], outcome.merge_commit_oid);
    assert_eq!(parts[1], initial_main.to_string());
    assert_eq!(parts[2], h1.to_string());

    // Verify overridden actor email via native git.
    assert_eq!(
        run_git(repo_tmp.path(), &["log", "-1", "--format=%ae", "main"]),
        "audit@distro.example"
    );

    // Verify frozen Trailers via native git.
    let raw_msg = run_git(repo_tmp.path(), &["log", "-1", "--format=%B", "main"]);
    assert!(raw_msg.contains("Posting-Kind: entry"));
    assert!(raw_msg.contains("Occurred-At: 2026-05-01"));
    assert!(raw_msg.contains("Confirmed-By: human-reviewer-01"));
    assert!(raw_msg.contains("Verified-Summary: PASS (pass=3, unverified=0, fail=0)"));
    assert!(raw_msg.contains(&format!(
        "Verified-Report-Sha256: {}",
        outcome.report.report_sha256
    )));
    assert!(raw_msg.contains("Session-Ref: session-2026-05-10-001"));
    assert!(raw_msg.contains("X-Audit-Ticket: TKT-9001"));
    assert!(raw_msg.contains("X-Audit-Cosigner: reviewer-02"));

    // Verify frozen `refs/notes/verify` via native git.
    let note_json = run_git(
        repo_tmp.path(),
        &["notes", "--ref=refs/notes/verify", "show", &h1.to_string()],
    );
    let parsed_note: serde_json::Value = serde_json::from_str(&note_json).unwrap();
    assert_eq!(
        parsed_note["report_sha256"].as_str(),
        Some(outcome.report.report_sha256.as_str())
    );
    assert_eq!(
        run_git(
            repo_tmp.path(),
            &["config", "--local", "--get", "ledger.lastKnownMain"]
        ),
        outcome.merge_commit_oid
    );

    // Raw UTF-8 path readability on main (no octal escaping).
    let files = repo.list_main_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "记录/条文核对.md");
}

#[test]
fn ring3_isolation_cas_and_case_collision_are_enforced() {
    let repo_tmp = TempDir::new("ring3");
    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let main_oid = repo.main_head_oid().unwrap();

    assert!(matches!(
        repo.create_branch("main", main_oid),
        Err(LedgerError::ProtectedMainBranch(_))
    ));
    assert!(matches!(
        repo.branch_handle("main"),
        Err(LedgerError::ProtectedMainBranch(_))
    ));
    assert!(matches!(
        repo.delete_branch("main"),
        Err(LedgerError::ProtectedMainBranch(_))
    ));

    let b = repo.create_branch("work-1", main_oid).unwrap();
    let c1 = b
        .write_file(main_oid, "docs/Report.md", "v1\n", "add Report.md")
        .unwrap();
    // Stale expected_branch_oid -> CAS conflict.
    assert!(matches!(
        b.write_file(main_oid, "docs/other.md", "x\n", "stale write"),
        Err(LedgerError::ReferenceOutOfDate { .. })
    ));
    // Case-insensitive collision on Windows/macOS.
    assert!(matches!(
        b.write_file(c1, "docs/report.md", "v2\n", "case collision"),
        Err(LedgerError::CaseCollision { .. })
    ));
    // File vs directory prefix collision.
    assert!(matches!(
        b.write_file(c1, "docs/Report.md/sub.txt", "v3\n", "file-dir collision"),
        Err(LedgerError::CaseCollision { .. })
    ));
    // main remains untouched by Ring 3 operations.
    assert_eq!(repo.main_head_oid().unwrap(), main_oid);
    assert!(repo.list_main_files().unwrap().is_empty());
}

#[test]
fn preview_merge_writes_zero_disk_objects_and_detects_conflicts() {
    let repo_tmp = TempDir::new("preview-mem");
    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let m0 = repo.main_head_oid().unwrap();

    // Seed a file on main via clean merge.
    let seed = repo.create_branch("seed", m0).unwrap();
    let s1 = seed
        .write_file(m0, "ledger.txt", "line-1\nline-2\n", "seed")
        .unwrap();
    let gate = repo.main_gate();
    let m1_out = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "seed",
                s1,
                m0,
                PostingKind::Entry,
                "2026-01-01",
                "op",
                "seed file",
            ),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();
    let m1 = gix::ObjectId::from_hex(m1_out.merge_commit_oid.as_bytes()).unwrap();

    // Branch A modifies line-1 and merges to main; Branch B modifies line-1 differently from m1.
    let ba = repo.create_branch("branch-a", m1).unwrap();
    let bb = repo.create_branch("branch-b", m1).unwrap();
    let a1 = ba
        .write_file(m1, "ledger.txt", "line-1-A\nline-2\n", "edit A")
        .unwrap();
    let b1 = bb
        .write_file(m1, "ledger.txt", "line-1-B\nline-2\n", "edit B")
        .unwrap();

    let m2_out = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "branch-a",
                a1,
                m1,
                PostingKind::Entry,
                "2026-01-02",
                "op",
                "merge A",
            ),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();
    let m2 = gix::ObjectId::from_hex(m2_out.merge_commit_oid.as_bytes()).unwrap();

    // Snapshot `.git/objects` BEFORE preview_merge.
    let objects_before = collect_object_files(repo.git_dir());
    let preview = gate
        .preview_merge("branch-b", Some(b1), Some(m2), &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let objects_after = collect_object_files(repo.git_dir());
    assert_eq!(objects_before, objects_after, "preview_merge must write 0 disk objects");
    assert!(preview.has_conflicts);
    assert_eq!(preview.conflict_paths, vec!["ledger.txt".to_string()]);
    assert!(repo.read_verify_note_for_commit(b1).unwrap().is_none());

    // Real merge MUST reject unresolved conflicts.
    let err = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "branch-b",
                b1,
                m2,
                PostingKind::Entry,
                "2026-01-03",
                "op",
                "conflict B",
            ),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, LedgerError::MergeConflict(_)));
    assert_eq!(repo.main_head_oid().unwrap(), m2);
}

#[test]
fn monotonicity_detects_external_main_rewrite() {
    let repo_tmp = TempDir::new("monotonic");
    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let m0 = repo.main_head_oid().unwrap();

    let b = repo.create_branch("b1", m0).unwrap();
    let c1 = b.write_file(m0, "a.txt", "hello\n", "c1").unwrap();
    let out = repo
        .main_gate()
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "b1",
                c1,
                m0,
                PostingKind::Entry,
                "2026-02-01",
                "op",
                "post 1",
            ),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();

    let reopened_ok = LedgerRepo::open(repo_tmp.path()).unwrap();
    assert!(matches!(
        reopened_ok.main_monotonicity(),
        MainMonotonicityStatus::Monotonic { .. }
    ));

    // Simulate external forced rewind of main back to m0.
    run_git(
        repo_tmp.path(),
        &["update-ref", "refs/heads/main", &m0.to_string()],
    );
    let reopened_bad = LedgerRepo::open(repo_tmp.path()).unwrap();
    match reopened_bad.main_monotonicity() {
        MainMonotonicityStatus::ExternalRewriteDetected {
            last_known_main,
            current_main,
            ..
        } => {
            assert_eq!(last_known_main, &out.merge_commit_oid);
            assert_eq!(current_main, &m0.to_string());
        }
        other => panic!("expected ExternalRewriteDetected, got {other:?}"),
    }
}

#[test]
fn three_light_gate_toctou_stale_claims_and_zero_check_fatigue_guard() {
    let repo_tmp = TempDir::new("three-light");
    let src_tmp = TempDir::new("three-light-src");
    let src_file = src_tmp.path().join("evidence.txt");
    fs::write(&src_file, "Reference value: 42.0 units\n").unwrap();

    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let source_root = SourceRoot::new(src_tmp.path()).unwrap();
    let evaluator = CompositeCheckEvaluator::new(Some(source_root.clone()));
    let gate = repo.main_gate();

    // 1. 0-check pure narrative record -> honestly UNVERIFIED, no forced checkbox.
    let m0 = repo.main_head_oid().unwrap();
    let b0 = repo.create_branch("pure-note", m0).unwrap();
    let h0 = b0.write_file(m0, "note.md", "plain observation\n", "note").unwrap();
    let out0 = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "pure-note",
                h0,
                m0,
                PostingKind::Entry,
                "2026-03-01",
                "op",
                "pure narrative",
            ),
            &evaluator,
            Some(&source_root),
        )
        .unwrap();
    assert_eq!(out0.report.overall_status, CheckStatus::Unverified);
    assert!(out0.report.is_no_checks());
    assert_eq!(
        out0.report.summary_trailer(),
        "UNVERIFIED (pass=0, unverified=0, fail=0)"
    );

    // 2. DateDiff out-of-window is an objective fact (PASS), NOT a kernel value judgment;
    //    only invalid math/dates or mismatched `expected_elapsed_days` hard-block as FAIL.
    let m1 = repo.main_head_oid().unwrap();
    let b_overdue = repo.create_branch("overdue-fact", m1).unwrap();
    let ho = b_overdue
        .write_file(m1, "overdue.md", "Event exceeded 7-day window (31 days).\n", "overdue")
        .unwrap();
    b_overdue
        .save_merge_proposal_draft(
            PostingKind::Entry,
            "2026-03-02",
            None,
            "honestly record overdue event",
            ho.to_string(),
            vec![CheckSpec::DateDiff {
                id: "d-overdue".into(),
                occurred_at: "2026-01-01".into(),
                reference_date: "2026-02-01".into(),
                window_days: Some(7),
                window_range: None,
                expected_elapsed_days: Some(31),
            }],
        )
        .unwrap();
    let overdue_report = gate
        .run_verification("overdue-fact", ho, &evaluator, Some(&source_root))
        .unwrap();
    assert_eq!(overdue_report.overall_status, CheckStatus::Pass);
    assert!(overdue_report.results[0].detail.contains("已超出 7 天窗口"));
    repo.delete_branch("overdue-fact").unwrap();

    // 3. Red light (FAIL) hard-blocks even when acknowledge_unverified = true.
    let b_fail = repo.create_branch("bad-calc", m1).unwrap();
    let hf = b_fail
        .write_file(m1, "calc.md", "wrong sum\n", "wrong calc")
        .unwrap();
    b_fail
        .save_merge_proposal_draft(
            PostingKind::Entry,
            "2026-03-02",
            None,
            "bad calc",
            hf.to_string(),
            vec![
                CheckSpec::Calc {
                    id: "c-bad".into(),
                    expression: "10 + 5".into(),
                    expected_result: Some("99".into()),
                    precision: None,
                },
                CheckSpec::DateDiff {
                    id: "d-wrong-days".into(),
                    occurred_at: "2026-01-01".into(),
                    reference_date: "2026-02-01".into(),
                    window_days: Some(7),
                    window_range: None,
                    expected_elapsed_days: Some(10),
                },
            ],
        )
        .unwrap();
    let mut req_fail = ConfirmMergeRequest::new(
        "bad-calc",
        hf,
        m1,
        PostingKind::Entry,
        "2026-03-02",
        "op",
        "must block",
    );
    req_fail.acknowledge_unverified = true;
    let err = gate
        .confirm_and_merge(req_fail, &evaluator, Some(&source_root))
        .unwrap_err();
    match err {
        LedgerError::VerificationFailed(report) => {
            assert_eq!(report.overall_status, CheckStatus::Fail);
            assert_eq!(report.fail_count, 2);
        }
        other => panic!("expected VerificationFailed, got {other:?}"),
    }

    // 3. TOCTOU live SHA-256 tamper guard (tamper between run_verification and confirm_and_merge).
    let b_toctou = repo.create_branch("toctou", m1).unwrap();
    let ht = b_toctou
        .write_file(m1, "ev.md", "42.0 units\n", "ev")
        .unwrap();
    let orig_sha = source_root.read_decoded("evidence.txt").unwrap().sha256;
    b_toctou
        .save_merge_proposal_draft(
            PostingKind::Entry,
            "2026-03-03",
            None,
            "check quote",
            ht.to_string(),
            vec![
                CheckSpec::VerifyQuote {
                    id: "q-live".into(),
                    rel_path: "evidence.txt".into(),
                    quote: "Reference value: 42.0 units".into(),
                    expected_sha256: Some(orig_sha),
                },
                CheckSpec::Calc {
                    id: "c-ok".into(),
                    expression: "21 * 2".into(),
                    expected_result: Some("42".into()),
                    precision: None,
                },
            ],
        )
        .unwrap();
    let pre_report = gate
        .run_verification("toctou", ht, &evaluator, Some(&source_root))
        .unwrap();
    assert_eq!(pre_report.overall_status, CheckStatus::Pass);

    // Mutate source file on disk AFTER verification!
    fs::write(&src_file, "Reference value: 42.0 units (mutated)\n").unwrap();
    let err = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "toctou",
                ht,
                m1,
                PostingKind::Entry,
                "2026-03-03",
                "op",
                "after tamper",
            ),
            &evaluator,
            Some(&source_root),
        )
        .unwrap_err();
    match err {
        LedgerError::UnverifiedRequiresAcknowledgement(rep) => {
            assert_eq!(rep.overall_status, CheckStatus::Unverified);
            assert_eq!(rep.unverified_count, 1);
            assert_eq!(rep.pass_count, 1);
        }
        other => panic!("expected UnverifiedRequiresAcknowledgement, got {other:?}"),
    }

    // 4. Stale claims when branch advances after proposal declaration.
    fs::write(&src_file, "Reference value: 42.0 units\n").unwrap();
    let b_stale = repo.create_branch("stale-branch", m1).unwrap();
    let hs1 = b_stale
        .write_file(m1, "s.md", "v1\n", "s1")
        .unwrap();
    b_stale
        .save_merge_proposal_draft(
            PostingKind::Entry,
            "2026-03-04",
            None,
            "declared at hs1",
            hs1.to_string(),
            vec![CheckSpec::Calc {
                id: "c1".into(),
                expression: "1+1".into(),
                expected_result: Some("2".into()),
                precision: None,
            }],
        )
        .unwrap();
    let hs2 = b_stale
        .write_file(hs1, "s.md", "v2\n", "s2")
        .unwrap();
    let stale_err = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "stale-branch",
                hs2,
                m1,
                PostingKind::Entry,
                "2026-03-04",
                "op",
                "stale merge",
            ),
            &evaluator,
            Some(&source_root),
        )
        .unwrap_err();
    match stale_err {
        LedgerError::UnverifiedRequiresAcknowledgement(rep) => {
            assert!(rep.claims_stale);
            assert_eq!(rep.overall_status, CheckStatus::Unverified);
            assert!(rep.summary_trailer().contains("stale=true"));
        }
        other => panic!("expected stale UNVERIFIED block, got {other:?}"),
    }
}

#[test]
fn kernel_slot1_composable_check_evaluator_and_slot2_restrict_only_gate_policy() {
    let repo_tmp = TempDir::new("slots");
    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let gate = repo.main_gate();

    // Register a custom deterministic evaluator ("even_total") while leaving "unknown_rule" unregistered.
    let evaluator = CompositeCheckEvaluator::new(None).with_custom(
        "even_total",
        |id: &str, _name: &str, _src: Option<&str>, payload: &serde_json::Value, _root: Option<&SourceRoot>| {
            let n = payload.get("value").and_then(|v| v.as_i64()).unwrap_or(-1);
            let status = if n >= 0 && n % 2 == 0 {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            };
            CheckResult {
                spec_id: id.to_string(),
                kind: CheckKind::Custom,
                status,
                source_rel_path: None,
                source_sha256: None,
                detail: format!("even_total({n}) => {status}"),
                context_excerpt: None,
            }
        },
    );

    let m0 = repo.main_head_oid().unwrap();

    // (a) Unregistered custom spec MUST honestly evaluate to UNVERIFIED (never fail-open).
    let b_unreg = repo.create_branch("custom-unreg", m0).unwrap();
    let hu = b_unreg.write_file(m0, "u.md", "u\n", "u").unwrap();
    b_unreg
        .save_merge_proposal_draft(
            PostingKind::Entry,
            "2026-06-01",
            None,
            "unregistered custom",
            hu.to_string(),
            vec![CheckSpec::Custom {
                id: "u1".into(),
                name: "unknown_rule".into(),
                source_rel_path: None,
                payload: json!({}),
            }],
        )
        .unwrap();
    assert!(matches!(
        gate.confirm_and_merge(
            ConfirmMergeRequest::new(
                "custom-unreg",
                hu,
                m0,
                PostingKind::Entry,
                "2026-06-01",
                "op",
                "unreg"
            ),
            &evaluator,
            None,
        ),
        Err(LedgerError::UnverifiedRequiresAcknowledgement(_))
    ));

    // (b) Custom FAIL hard-blocks AND permissive GatePolicy is NEVER even invoked!
    let b_cfail = repo.create_branch("custom-fail", m0).unwrap();
    let hcf = b_cfail.write_file(m0, "cf.md", "cf\n", "cf").unwrap();
    b_cfail
        .save_merge_proposal_draft(
            PostingKind::Entry,
            "2026-06-01",
            None,
            "odd total fails",
            hcf.to_string(),
            vec![CheckSpec::Custom {
                id: "k1".into(),
                name: "even_total".into(),
                source_rel_path: None,
                payload: json!({ "value": 7 }),
            }],
        )
        .unwrap();
    let policy_called = Arc::new(AtomicBool::new(false));
    let policy_called_flag = Arc::clone(&policy_called);
    let always_allow = move |_ctx: &GatePolicyContext<'_>| -> Result<(), String> {
        policy_called_flag.store(true, Ordering::SeqCst);
        Ok(())
    };
    let mut req_cf = ConfirmMergeRequest::new(
        "custom-fail",
        hcf,
        m0,
        PostingKind::Entry,
        "2026-06-01",
        "op",
        "custom fail",
    );
    req_cf.acknowledge_unverified = true;
    assert!(matches!(
        gate.confirm_and_merge_with_policy(req_cf, &evaluator, None, &always_allow),
        Err(LedgerError::VerificationFailed(_))
    ));
    assert!(
        !policy_called.load(Ordering::SeqCst),
        "GatePolicy must never run or override a kernel FAIL"
    );

    // (c) Custom PASS + restrict-only LSM PolicyChain requiring X-Enterprise-Approval trailer.
    let b_ok = repo.create_branch("custom-pass", m0).unwrap();
    let hok = b_ok.write_file(m0, "ok.md", "even=8\n", "ok").unwrap();
    b_ok.save_merge_proposal_draft(
        PostingKind::Entry,
        "2026-06-02",
        None,
        "even total passes",
        hok.to_string(),
        vec![CheckSpec::Custom {
            id: "k2".into(),
            name: "even_total".into(),
            source_rel_path: None,
            payload: json!({ "value": 8 }),
        }],
    )
    .unwrap();

    let policy_chain = PolicyChain::new()
        .with(|ctx: &GatePolicyContext<'_>| {
            if ctx.diffs.is_empty() {
                Err("禁止空变更合入".into())
            } else {
                Ok(())
            }
        })
        .with(|ctx: &GatePolicyContext<'_>| {
            let has_approval = ctx
                .request
                .extra_trailers
                .iter()
                .any(|(k, _)| k == "X-Enterprise-Approval");
            if has_approval {
                Ok(())
            } else {
                Err("缺少 X-Enterprise-Approval 会签凭证".into())
            }
        });

    let denied = gate
        .confirm_and_merge_with_policy(
            ConfirmMergeRequest::new(
                "custom-pass",
                hok,
                m0,
                PostingKind::Entry,
                "2026-06-02",
                "op",
                "without approval",
            ),
            &evaluator,
            None,
            &policy_chain,
        )
        .unwrap_err();
    assert!(matches!(denied, LedgerError::PolicyDenied(_)));
    assert_eq!(repo.main_head_oid().unwrap(), m0);
    assert!(repo.branch_handle("custom-pass").is_ok());
    assert!(repo.list_main_files().unwrap().is_empty());
    // Verify no merge commit was recorded on main's history.
    assert_eq!(repo.main_first_parent_history(10).unwrap().len(), 1);

    let approved = gate
        .confirm_and_merge_with_policy(
            ConfirmMergeRequest::new(
                "custom-pass",
                hok,
                m0,
                PostingKind::Entry,
                "2026-06-02",
                "op",
                "with approval",
            )
            .with_extra_trailer("X-Enterprise-Approval", "SIG-2026-ALPHA"),
            &evaluator,
            None,
            &policy_chain,
        )
        .unwrap();
    assert_eq!(approved.report.overall_status, CheckStatus::Pass);
    assert!(approved.branch_deleted);
}

#[test]
fn accounting_three_way_correction_ancestry_and_dual_timelines() {
    let repo_tmp = TempDir::new("accounting");
    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let gate = repo.main_gate();

    // Posting 1: Entry with business date 2026-04-10.
    let m0 = repo.main_head_oid().unwrap();
    let b1 = repo.create_branch("p1", m0).unwrap();
    let h1 = b1.write_file(m0, "f1.md", "entry 1\n", "p1").unwrap();
    let out1 = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "p1",
                h1,
                m0,
                PostingKind::Entry,
                "2026-04-10",
                "op1",
                "First entry",
            )
            .with_extra_trailer("X-Ledger-Seq", "1"),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();
    let m1 = gix::ObjectId::from_hex(out1.merge_commit_oid.as_bytes()).unwrap();

    // Reject correction pointing to side-branch 2nd-parent commit `h1`!
    let b_bad = repo.create_branch("bad-corr", m1).unwrap();
    let hb = b_bad.write_file(m1, "f1.md", "fixed\n", "bad corr").unwrap();
    let mut bad_req = ConfirmMergeRequest::new(
        "bad-corr",
        hb,
        m1,
        PostingKind::Correction,
        "2026-04-11",
        "op1",
        "Invalid correction target",
    );
    bad_req.corrects_commit = Some(h1.to_string());
    assert!(matches!(
        gate.confirm_and_merge(bad_req, &UnverifiedFallbackEvaluator, None),
        Err(LedgerError::InvalidCorrectionTarget(_))
    ));
    repo.delete_branch("bad-corr").unwrap();

    // Posting 2: Backfilled earlier business date 2026-04-01 (EstimateChange).
    let b2 = repo.create_branch("p2", m1).unwrap();
    let h2 = b2.write_file(m1, "f2.md", "estimate\n", "p2").unwrap();
    let out2 = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "p2",
                h2,
                m1,
                PostingKind::EstimateChange,
                "2026-04-01",
                "op2",
                "Backfilled estimate",
            )
            .with_extra_trailer("X-Ledger-Seq", "2"),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();
    let m2 = gix::ObjectId::from_hex(out2.merge_commit_oid.as_bytes()).unwrap();

    // Posting 3: Valid Correction anchored to `m1` on main's first-parent chain.
    let b3 = repo.create_branch("p3", m2).unwrap();
    let h3 = b3.write_file(m2, "f1.md", "entry 1 corrected\n", "p3").unwrap();
    let mut corr_req = ConfirmMergeRequest::new(
        "p3",
        h3,
        m2,
        PostingKind::Correction,
        "2026-04-12",
        "op3",
        "Correct first entry",
    )
    .with_extra_trailer("X-Ledger-Seq", "3");
    corr_req.corrects_commit = Some(m1.to_string());
    let out3 = gate
        .confirm_and_merge(corr_req, &UnverifiedFallbackEvaluator, None)
        .unwrap();

    // Original record at m1 is permanently preserved on disk.
    let orig_bytes = repo.read_file_at_commit(m1, "f1.md").unwrap().unwrap();
    assert_eq!(orig_bytes, b"entry 1\n");

    // Event timeline: ordered by Occurred-At (p2: 04-01, p1: 04-10, p3: 04-12).
    let event_tl = repo.event_timeline().unwrap();
    assert_eq!(event_tl.len(), 3);
    assert_eq!(event_tl[0].commit_oid, out2.merge_commit_oid);
    assert_eq!(event_tl[1].commit_oid, out1.merge_commit_oid);
    assert_eq!(event_tl[2].commit_oid, out3.merge_commit_oid);
    assert!(!event_tl[1].effective);
    assert_eq!(event_tl[1].corrected_by, vec![out3.merge_commit_oid.clone()]);
    assert!(event_tl[0].effective);
    assert!(event_tl[2].effective);
    assert_eq!(
        event_tl[1].extra_trailers,
        vec![("X-Ledger-Seq".to_string(), "1".to_string())]
    );

    // Posting timeline: ordered by Confirmed-At / posting chain (p1, p2, p3).
    let posting_tl = repo.posting_timeline().unwrap();
    assert_eq!(posting_tl.len(), 3);
    assert_eq!(posting_tl[0].commit_oid, out1.merge_commit_oid);
    assert_eq!(posting_tl[1].commit_oid, out2.merge_commit_oid);
    assert_eq!(posting_tl[2].commit_oid, out3.merge_commit_oid);
}

#[test]
fn source_root_mounts_and_search_respect_boundaries() {
    let primary = TempDir::new("src-primary");
    let named = TempDir::new("src-named");
    let plugin = TempDir::new("src-plugin");

    fs::write(primary.path().join("a.md"), "primary clause 100\n").unwrap();
    fs::write(primary.path().join("metrics.csv"), "item,amount\nalpha,250\n").unwrap();
    fs::write(primary.path().join("image.png"), [0x89, b'P', b'N', b'G', 0x00, 0x01]).unwrap();
    fs::write(named.path().join("b.json"), "{\"standard\": 200}\n").unwrap();
    fs::write(plugin.path().join("c.log"), "plugin reference 300\n").unwrap();

    let mut extra = BTreeMap::new();
    extra.insert("std".to_string(), named.path().to_path_buf());
    let mut plugins = BTreeMap::new();
    plugins.insert("pack1".to_string(), plugin.path().to_path_buf());

    let root = SourceRoot::from_mounts_with_sources(Some(primary.path()), extra, plugins)
        .unwrap()
        .unwrap();

    // Format-agnostic byte probe picks up .md/.csv/.json/.log while skipping NUL-bearing binary.
    let files = root.list_text_files().unwrap();
    assert_eq!(
        files,
        vec![
            "a.md".to_string(),
            "metrics.csv".to_string(),
            "source:std/b.json".to_string(),
            "plugin:pack1/c.log".to_string()
        ]
    );

    // Traversal rejected across all namespaces.
    assert!(root.resolve_path("../outside.txt").is_err());
    assert!(root.resolve_path("source:std/../outside.txt").is_err());
    assert!(root.resolve_path("plugin:pack1/../outside.txt").is_err());

    let res = search_source(&root, &SearchOptions::literal("reference 300")).unwrap();
    assert_eq!(res.matches.len(), 1);
    assert_eq!(res.matches[0].rel_path, "plugin:pack1/c.log");
    assert_eq!(res.files_searched, 4);
}

#[test]
fn concurrent_cas_conflict_on_main_zero_lost_commits() {
    let repo_tmp = TempDir::new("cas-race");
    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let base_main = repo.main_head_oid().unwrap();

    let b1 = repo.create_branch("branch-a", base_main).unwrap();
    let h1 = b1.write_file(base_main, "a.md", "record A\n", "add a").unwrap();
    let b2 = repo.create_branch("branch-b", base_main).unwrap();
    let h2 = b2.write_file(base_main, "b.md", "record B\n", "add b").unwrap();

    let gate = repo.main_gate();
    let barrier = Arc::new(Barrier::new(2));

    let g1 = gate.clone();
    let bar1 = Arc::clone(&barrier);
    let t1 = std::thread::spawn(move || {
        let req = ConfirmMergeRequest::new(
            "branch-a",
            h1,
            base_main,
            PostingKind::Entry,
            "2026-07-01",
            "op-a",
            "Merge A",
        );
        bar1.wait();
        g1.confirm_and_merge(req, &UnverifiedFallbackEvaluator, None)
    });

    let g2 = gate.clone();
    let bar2 = Arc::clone(&barrier);
    let t2 = std::thread::spawn(move || {
        let req = ConfirmMergeRequest::new(
            "branch-b",
            h2,
            base_main,
            PostingKind::Entry,
            "2026-07-01",
            "op-b",
            "Merge B",
        );
        bar2.wait();
        g2.confirm_and_merge(req, &UnverifiedFallbackEvaluator, None)
    });

    let (winner, loser_err) = match (t1.join().unwrap(), t2.join().unwrap()) {
        (Ok(ok), Err(err)) | (Err(err), Ok(ok)) => (ok, err),
        (Ok(_), Ok(_)) => panic!("both concurrent merges against same main head must not succeed"),
        (Err(e1), Err(e2)) => panic!("one concurrent merge must succeed: e1={e1}, e2={e2}"),
    };
    assert!(matches!(
        loser_err,
        LedgerError::ReferenceOutOfDate { .. } | LedgerError::MainHeadDrifted { .. }
    ));

    let winner_oid = gix::ObjectId::from_hex(winner.merge_commit_oid.as_bytes()).unwrap();
    let (rem_branch, rem_head) = if winner.merged_branch_oid == h1 {
        ("branch-b", h2)
    } else {
        ("branch-a", h1)
    };
    gate.confirm_and_merge(
        ConfirmMergeRequest::new(
            rem_branch,
            rem_head,
            winner_oid,
            PostingKind::Entry,
            "2026-07-01",
            "op-retry",
            "Retry remaining branch",
        ),
        &UnverifiedFallbackEvaluator,
        None,
    )
    .unwrap();

    let paths: Vec<String> = repo
        .list_main_files()
        .unwrap()
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(paths, vec!["a.md".to_string(), "b.md".to_string()]);
}

#[test]
fn concurrent_notes_writes_succeed_without_cas_collision() {
    let repo_tmp = TempDir::new("notes-race");
    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let m0 = repo.main_head_oid().unwrap();
    let b = repo.create_branch("notes-work", m0).unwrap();

    let mut commits = Vec::new();
    let mut parent = m0;
    for i in 0..6 {
        parent = b
            .write_file(parent, &format!("f{i}.txt"), format!("payload {i}\n"), "step")
            .unwrap();
        commits.push(parent);
    }

    let gix_ts =
        Arc::new(gix::ThreadSafeRepository::open_opts(repo.repo_dir(), isolated_open_options()).unwrap());
    let barrier = Arc::new(Barrier::new(commits.len()));
    let handles: Vec<_> = commits
        .iter()
        .enumerate()
        .map(|(idx, &oid)| {
            let ts = Arc::clone(&gix_ts);
            let bar = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let local = ts.to_thread_local();
                let report = VerifyReport::from_results(
                    oid.to_string(),
                    vec![],
                    vec![CheckResult {
                        spec_id: format!("s-{idx}"),
                        kind: CheckKind::Calc,
                        status: CheckStatus::Pass,
                        source_rel_path: None,
                        source_sha256: None,
                        detail: "ok".into(),
                        context_excerpt: None,
                    }],
                );
                bar.wait();
                notes::write_verify_note(&local, oid, &report)
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap().unwrap();
    }
    for &oid in &commits {
        let read_back = repo.read_verify_note_for_commit(oid).unwrap().unwrap();
        assert_eq!(read_back.branch_head, oid.to_string());
        assert_eq!(read_back.overall_status, CheckStatus::Pass);
    }
}

#[test]
fn orphan_branch_without_merge_base_is_rejected() {
    let repo_tmp = TempDir::new("orphan");
    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let m0 = repo.main_head_oid().unwrap();

    let raw = gix::ThreadSafeRepository::open_opts(repo.repo_dir(), isolated_open_options())
        .unwrap()
        .to_thread_local();
    let sig = gix::actor::Signature {
        name: "Test".into(),
        email: "t@localhost".into(),
        time: gix::date::Time::new(1_700_000_000, 0),
    };
    let mut tb = gix::date::parse::TimeBuf::default();
    let sig_ref = sig.to_ref(&mut tb);
    let blob = raw.write_blob(b"orphan\n").unwrap().detach();
    let mut ed = raw.edit_tree(raw.empty_tree().id).unwrap();
    ed.upsert("orphan.txt", gix::objs::tree::EntryKind::Blob, blob)
        .unwrap();
    let tree = ed.write().unwrap().detach();
    let orphan_oid = raw
        .new_commit_as(
            sig_ref,
            sig_ref,
            "orphan root",
            tree,
            Vec::<gix::ObjectId>::new(),
        )
        .unwrap()
        .id;
    raw.reference(
        "refs/heads/orphan",
        orphan_oid,
        gix::refs::transaction::PreviousValue::MustNotExist,
        "create orphan",
    )
    .unwrap();

    let gate = repo.main_gate();
    assert!(matches!(
        gate.preview_merge("orphan", Some(orphan_oid), Some(m0), &UnverifiedFallbackEvaluator, None),
        Err(LedgerError::MissingMergeBase(_))
    ));
    assert!(matches!(
        gate.confirm_and_merge(
            ConfirmMergeRequest::new(
                "orphan",
                orphan_oid,
                m0,
                PostingKind::Entry,
                "2026-07-02",
                "op",
                "merge orphan",
            ),
            &UnverifiedFallbackEvaluator,
            None,
        ),
        Err(LedgerError::MissingMergeBase(_))
    ));
}

#[test]
fn ledger_id_persists_across_repo_move_and_stale_locks_are_detected() {
    let parent = TempDir::new("move-lock");
    let dir_a = parent.path().join("ledger-a");
    let dir_b = parent.path().join("ledger-b");

    let repo_a = LedgerRepo::init(&dir_a).unwrap();
    let orig_id = repo_a.ledger_id();
    drop(repo_a);

    fs::rename(&dir_a, &dir_b).unwrap();
    let lock_path = dir_b.join(".git").join("refs").join("heads").join("main.lock");
    fs::write(&lock_path, b"stale").unwrap();

    let mut repo_b = LedgerRepo::open(&dir_b).unwrap();
    assert_eq!(repo_b.ledger_id(), orig_id);
    assert_eq!(repo_b.stale_lock_files().len(), 1);
    assert_eq!(
        repo_b.stale_lock_files()[0].path.file_name().unwrap(),
        "main.lock"
    );

    fs::remove_file(&lock_path).unwrap();
    repo_b.refresh_diagnostics().unwrap();
    assert!(repo_b.stale_lock_files().is_empty());
}

#[test]
fn claims_never_fold_and_custom_evaluator_missing_source_sha_downgrades_toctou() {
    let repo_tmp = TempDir::new("no-fold");
    let src_tmp = TempDir::new("no-fold-src");
    let file_a = src_tmp.path().join("A.txt");
    fs::write(&file_a, "version 1 statement\n").unwrap();
    let sha_v1 = compute_file_sha256(&file_a).unwrap();
    fs::write(&file_a, "version 2 statement\n").unwrap();
    let sha_v2 = compute_file_sha256(&file_a).unwrap();
    assert_ne!(sha_v1, sha_v2);

    let repo = LedgerRepo::init(repo_tmp.path()).unwrap();
    let m0 = repo.main_head_oid().unwrap();
    let b = repo.create_branch("no-fold", m0).unwrap();
    let h1 = b.write_file(m0, "out.md", "cited\n", "draft").unwrap();

    let source_root = SourceRoot::new(src_tmp.path()).unwrap();
    // Register a custom evaluator that returns PASS with source_rel_path but omits source_sha256.
    let evaluator = CompositeCheckEvaluator::new(Some(source_root.clone())).with_custom(
        "lazy_source_check",
        |id: &str, _name: &str, src: Option<&str>, _payload: &serde_json::Value, _root: Option<&SourceRoot>| {
            CheckResult {
                spec_id: id.to_string(),
                kind: CheckKind::Custom,
                status: CheckStatus::Pass,
                source_rel_path: src.map(ToOwned::to_owned),
                source_sha256: None,
                detail: "claimed pass without sha256".into(),
                context_excerpt: None,
            }
        },
    );

    // 1. Same source with stale v1 + fresh v2 MUST NOT fold in either order.
    b.save_merge_proposal_draft(
        PostingKind::Entry,
        "2026-07-03",
        None,
        "no fold check",
        h1.to_string(),
        vec![
            CheckSpec::VerifyQuote {
                id: "q-v2".into(),
                rel_path: "A.txt".into(),
                quote: "version 2 statement".into(),
                expected_sha256: Some(sha_v2),
            },
            CheckSpec::VerifyQuote {
                id: "q-v1-stale".into(),
                rel_path: "A.txt".into(),
                quote: "version 1 statement".into(),
                expected_sha256: Some(sha_v1),
            },
        ],
    )
    .unwrap();
    let rep = repo
        .main_gate()
        .run_verification("no-fold", h1, &evaluator, Some(&source_root))
        .unwrap();
    assert_eq!(rep.overall_status, CheckStatus::Unverified);
    assert_eq!(rep.results.len(), 2);
    assert_eq!(rep.pass_count, 1);
    assert_eq!(rep.unverified_count, 1);

    // 2. Custom evaluator omitting source_sha256 on a source-backed PASS MUST be downgraded by TOCTOU.
    b.save_merge_proposal_draft(
        PostingKind::Entry,
        "2026-07-03",
        None,
        "missing sha custom",
        h1.to_string(),
        vec![CheckSpec::Custom {
            id: "c-no-sha".into(),
            name: "lazy_source_check".into(),
            source_rel_path: Some("A.txt".into()),
            payload: json!({}),
        }],
    )
    .unwrap();
    let rep_custom = repo
        .main_gate()
        .run_verification("no-fold", h1, &evaluator, Some(&source_root))
        .unwrap();
    assert_eq!(rep_custom.overall_status, CheckStatus::Unverified);
    assert_eq!(rep_custom.unverified_count, 1);
    assert!(rep_custom.results[0].detail.contains("TOCTOU"));
}

#[test]
fn main_gate_hard_blocks_merge_after_external_main_reset_and_preserves_last_known_main() {
    let tmp = TempDir::new("monotonic-gate");
    let dir = tmp.path();
    let repo = LedgerRepo::init(dir).unwrap();
    let m0 = repo.main_head_oid().unwrap();
    let eval = CompositeCheckEvaluator::new(None);

    // 1. Advance `main` cleanly once so `ledger.lastKnownMain` = m1.
    let b1 = repo.create_branch("step-1", m0).unwrap();
    let h1 = b1.write_file(m0, "entry.md", "v1\n", "v1").unwrap();
    let out1 = repo
        .main_gate()
        .confirm_and_merge(
            ConfirmMergeRequest::new("step-1", h1, m0, PostingKind::Entry, "2026-08-01", "op", "s1"),
            &eval,
            None,
        )
        .unwrap();
    let m1 = out1.merge_commit_oid.clone();

    // 2. Prepare another valid working branch anchored on m0, then externally roll `main` back to m0.
    let b2 = repo.create_branch("after-reset", m0).unwrap();
    let h2 = b2.write_file(m0, "other.md", "v2\n", "v2").unwrap();
    let status = Command::new("git")
        .args(["-C", dir.to_str().unwrap(), "update-ref", "refs/heads/main", &m0.to_string()])
        .status()
        .expect("git update-ref rollback");
    assert!(status.success());

    // 3. Even when caller supplies the rolled-back `expected_main_head = m0`, MainGate MUST hard-block
    //    BEFORE consulting GatePolicy and MUST NOT overwrite `ledger.lastKnownMain`.
    struct SpyPolicy(AtomicBool);
    impl GatePolicy for SpyPolicy {
        fn check_merge(&self, _ctx: &GatePolicyContext<'_>) -> Result<(), String> {
            self.0.store(true, Ordering::SeqCst);
            Ok(())
        }
    }
    let spy = SpyPolicy(AtomicBool::new(false));
    let err = repo
        .main_gate()
        .confirm_and_merge_with_policy(
            ConfirmMergeRequest::new(
                "after-reset",
                h2,
                m0,
                PostingKind::Entry,
                "2026-08-02",
                "op",
                "should block",
            ),
            &eval,
            None,
            &spy,
        )
        .unwrap_err();

    match err {
        LedgerError::MainHistoryRewritten {
            last_known_main,
            current_main,
        } => {
            assert_eq!(last_known_main, m1);
            assert_eq!(current_main, m0.to_string());
        }
        other => panic!("expected MainHistoryRewritten, got {other:?}"),
    }
    assert!(
        !spy.0.load(Ordering::SeqCst),
        "GatePolicy must NOT be consulted when monotonic non-rewrite invariant fails"
    );

    // 4. Verify `.git/config` `ledger.lastKnownMain` was NEVER clobbered.
    let cfg_out = Command::new("git")
        .args(["-C", dir.to_str().unwrap(), "config", "--local", "--get", "ledger.lastKnownMain"])
        .output()
        .unwrap();
    assert!(cfg_out.status.success());
    assert_eq!(String::from_utf8_lossy(&cfg_out.stdout).trim(), m1);
}
