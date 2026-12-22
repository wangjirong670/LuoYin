use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("luoyin-cli-e2e-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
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

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_luoyin")
}

fn run_luoyin(args: &[&str]) -> std::process::Output {
    Command::new(bin_path())
        .args(args)
        .output()
        .expect("execute luoyin binary")
}

#[test]
fn end_to_end_draft_verify_seal_correction_dual_timeline_and_native_git_abi() {
    let tmp = TempDir::new("full_chain");
    let data_dir = tmp.path().join("data");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    let src_file = source_dir.join("record.txt");
    fs::write(
        &src_file,
        "Header: Audit Reference\nAmount: 250.00 EUR\nDate: 2026-06-01\n",
    )
    .unwrap();

    let data_s = data_dir.to_str().unwrap();
    let src_s = source_dir.to_str().unwrap();

    // 1. Read-only `status` must NOT create `<data_dir>/ledgers`
    let st_out = run_luoyin(&["--data-dir", data_s, "--source-dir", src_s, "status", "--json"]);
    assert!(st_out.status.success(), "stderr: {}", String::from_utf8_lossy(&st_out.stderr));
    let st: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st["ok"], true);
    assert_eq!(st["ledger_count"], 0);
    assert!(!data_dir.join("ledgers").exists());

    // 2. Create ledger, list, and show via 8-char prefix
    let cr_out = run_luoyin(&["--data-dir", data_s, "ledger", "create", "fin-audit", "--json"]);
    assert!(cr_out.status.success(), "stderr: {}", String::from_utf8_lossy(&cr_out.stderr));
    let created: Value = serde_json::from_slice(&cr_out.stdout).unwrap();
    let ledger_id = created["ledger"]["ledger_id"].as_str().unwrap().to_string();
    let short_id = &ledger_id[..8];

    let ls_out = run_luoyin(&["--data-dir", data_s, "ledger", "list", "--json"]);
    assert!(ls_out.status.success());
    let ls_json: Value = serde_json::from_slice(&ls_out.stdout).unwrap();
    assert_eq!(ls_json["ledgers"].as_array().unwrap().len(), 1);

    let show_out = run_luoyin(&["--data-dir", data_s, "ledger", "show", short_id, "--json"]);
    assert!(show_out.status.success());
    let show_json: Value = serde_json::from_slice(&show_out.stdout).unwrap();
    assert_eq!(show_json["ledger"]["ledger_id"], ledger_id);

    // 3. Create working branch, reject mutating/deleting protected `main` (exit code 2)
    let br_out = run_luoyin(&[
        "--data-dir",
        data_s,
        "branch",
        "create",
        "--ledger",
        short_id,
        "draft-entry-1",
        "--json",
    ]);
    assert!(br_out.status.success());

    let write_main = run_luoyin(&[
        "--data-dir",
        data_s,
        "branch",
        "write",
        "--ledger",
        short_id,
        "--branch",
        "main",
        "--path",
        "illegal.md",
        "--content",
        "nope",
        "--json",
    ]);
    assert_eq!(write_main.status.code(), Some(2));

    let del_main = run_luoyin(&[
        "--data-dir",
        data_s,
        "branch",
        "delete",
        "--ledger",
        short_id,
        "main",
        "--json",
    ]);
    assert_eq!(del_main.status.code(), Some(2));

    // 4. Write draft file onto Ring 3 working branch & inspect diff
    let w_out = run_luoyin(&[
        "--data-dir",
        data_s,
        "branch",
        "write",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--path",
        "entry.md",
        "--content",
        "Confirmed amount: 250.00 EUR\n",
        "--message",
        "draft initial entry",
        "--json",
    ]);
    assert!(w_out.status.success());
    let branch_head = serde_json::from_slice::<Value>(&w_out.stdout).unwrap()["new_head_oid"]
        .as_str()
        .unwrap()
        .to_string();

    let diff_out = run_luoyin(&[
        "--data-dir",
        data_s,
        "branch",
        "diff",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--json",
    ]);
    assert!(diff_out.status.success());
    let diff_json: Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert_eq!(diff_json["diff"]["diffs"].as_array().unwrap().len(), 1);

    // 5. Failing verify_quote claim -> review --no-verify writes zero notes; merge hard-blocks (exit 3)
    let bad_claims = json!([
        {
            "kind": "verify_quote",
            "id": "q-bad",
            "rel_path": "record.txt",
            "quote": "NON_EXISTENT_QUOTE_LINE"
        }
    ])
    .to_string();
    let prop_bad = run_luoyin(&[
        "--data-dir",
        data_s,
        "branch",
        "propose",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--kind",
        "entry",
        "--occurred-at",
        "2026-06-10T10:00:00Z",
        "--summary",
        "bad quote test",
        "--claims-json",
        &bad_claims,
        "--json",
    ]);
    assert!(prop_bad.status.success());

    let rev_dry = run_luoyin(&[
        "--data-dir",
        data_s,
        "--source-dir",
        src_s,
        "review",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--no-verify",
        "--json",
    ]);
    assert!(rev_dry.status.success());
    let note_missing = run_luoyin(&[
        "--data-dir",
        data_s,
        "ledger",
        "verify-note",
        short_id,
        &branch_head,
        "--json",
    ]);
    assert_eq!(note_missing.status.code(), Some(6));

    let merge_fail = run_luoyin(&[
        "--data-dir",
        data_s,
        "--source-dir",
        src_s,
        "merge",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--kind",
        "entry",
        "--occurred-at",
        "2026-06-10T10:00:00Z",
        "--subject",
        "must block",
        "--ack-unverified",
        "--json",
    ]);
    assert_eq!(merge_fail.status.code(), Some(3), "FAIL must exit 3");
    let fail_json: Value = serde_json::from_slice(&merge_fail.stdout).unwrap();
    assert_eq!(fail_json["code"], "verification_failed_blocked");

    // 6. Yellow-light unregistered custom claim -> exit code 4 without --ack-unverified
    let yellow_claims = json!([
        {
            "kind": "custom",
            "id": "cust-1",
            "name": "unregistered_custom_rule",
            "payload": {}
        }
    ])
    .to_string();
    let prop_yellow = run_luoyin(&[
        "--data-dir",
        data_s,
        "branch",
        "propose",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--kind",
        "entry",
        "--occurred-at",
        "2026-06-10T10:00:00Z",
        "--summary",
        "yellow test",
        "--claims-json",
        &yellow_claims,
        "--json",
    ]);
    assert!(prop_yellow.status.success());

    let merge_yellow = run_luoyin(&[
        "--data-dir",
        data_s,
        "--source-dir",
        src_s,
        "merge",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--kind",
        "entry",
        "--occurred-at",
        "2026-06-10T10:00:00Z",
        "--subject",
        "yellow without ack",
        "--json",
    ]);
    assert_eq!(merge_yellow.status.code(), Some(4), "UNVERIFIED must exit 4");

    // 7. All three built-in physical axioms PASS -> review persists refs/notes/verify
    let good_claims = json!([
        {
            "kind": "verify_quote",
            "id": "q-1",
            "rel_path": "record.txt",
            "quote": "Amount: 250.00 EUR"
        },
        {
            "kind": "calc",
            "id": "c-1",
            "expression": "200 + 50",
            "expected_result": "250"
        },
        {
            "kind": "date_diff",
            "id": "d-1",
            "occurred_at": "2026-06-01",
            "reference_date": "2026-06-10",
            "expected_elapsed_days": 9
        }
    ])
    .to_string();
    let prop_good = run_luoyin(&[
        "--data-dir",
        data_s,
        "branch",
        "propose",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--kind",
        "entry",
        "--occurred-at",
        "2026-06-10T10:00:00Z",
        "--summary",
        "all axioms verified",
        "--claims-json",
        &good_claims,
        "--json",
    ]);
    assert!(prop_good.status.success());

    let rev_ok = run_luoyin(&[
        "--data-dir",
        data_s,
        "--source-dir",
        src_s,
        "review",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--json",
    ]);
    assert!(rev_ok.status.success());
    let rev_json: Value = serde_json::from_slice(&rev_ok.stdout).unwrap();
    assert_eq!(rev_json["preview"]["report"]["overall_status"], "PASS");

    let note_ok = run_luoyin(&[
        "--data-dir",
        data_s,
        "ledger",
        "verify-note",
        short_id,
        &branch_head,
        "--json",
    ]);
    assert!(note_ok.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&note_ok.stdout).unwrap()["report"]["overall_status"],
        "PASS"
    );

    // 8. TOCTOU source tampering -> live re-check blocks merge with exit code 3!
    fs::write(&src_file, "Header: Tampered\nAmount: 999.00 EUR\n").unwrap();
    let merge_toctou = run_luoyin(&[
        "--data-dir",
        data_s,
        "--source-dir",
        src_s,
        "merge",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--kind",
        "entry",
        "--occurred-at",
        "2026-06-10T10:00:00Z",
        "--subject",
        "tampered",
        "--json",
    ]);
    assert_eq!(merge_toctou.status.code(), Some(3));

    // Restore source and seal entry onto main with X-<Distro>-* trailer + Session-Ref
    fs::write(
        &src_file,
        "Header: Audit Reference\nAmount: 250.00 EUR\nDate: 2026-06-01\n",
    )
    .unwrap();
    let merge1 = run_luoyin(&[
        "--data-dir",
        data_s,
        "--source-dir",
        src_s,
        "merge",
        "--ledger",
        short_id,
        "--branch",
        "draft-entry-1",
        "--kind",
        "entry",
        "--occurred-at",
        "2026-06-10T10:00:00Z",
        "--subject",
        "seal verified entry 1",
        "--confirmed-by",
        "chief-reviewer",
        "--session-ref",
        "sess-cli-audit-1",
        "--trailer",
        "X-Distro-Ticket=AUD-42",
        "--json",
    ]);
    assert!(merge1.status.success(), "stderr: {}", String::from_utf8_lossy(&merge1.stderr));
    let m1_json: Value = serde_json::from_slice(&merge1.stdout).unwrap();
    let commit1_oid = m1_json["outcome"]["merge_commit_oid"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(m1_json["outcome"]["branch_deleted"], true);

    // 9. Backdated correction referencing commit1_oid -> dual timeline verification
    assert!(
        run_luoyin(&[
            "--data-dir",
            data_s,
            "branch",
            "create",
            "--ledger",
            short_id,
            "corr-1",
            "--json",
        ])
        .status
        .success()
    );
    assert!(
        run_luoyin(&[
            "--data-dir",
            data_s,
            "branch",
            "write",
            "--ledger",
            short_id,
            "--branch",
            "corr-1",
            "--path",
            "entry.md",
            "--content",
            "Corrected amount: 250.00 EUR (backdated)\n",
            "--json",
        ])
        .status
        .success()
    );
    let merge2 = run_luoyin(&[
        "--data-dir",
        data_s,
        "merge",
        "--ledger",
        short_id,
        "--branch",
        "corr-1",
        "--kind",
        "correction",
        "--occurred-at",
        "2026-06-02T08:00:00Z",
        "--corrects-commit",
        &commit1_oid,
        "--subject",
        "backdated correction",
        "--confirmed-by",
        "chief-reviewer",
        "--json",
    ]);
    assert!(merge2.status.success(), "stderr: {}", String::from_utf8_lossy(&merge2.stderr));
    let commit2_oid = serde_json::from_slice::<Value>(&merge2.stdout).unwrap()["outcome"]
        ["merge_commit_oid"]
        .as_str()
        .unwrap()
        .to_string();

    let tl_out = run_luoyin(&[
        "--data-dir",
        data_s,
        "ledger",
        "timeline",
        short_id,
        "--view",
        "both",
        "--json",
    ]);
    assert!(tl_out.status.success());
    let tl: Value = serde_json::from_slice(&tl_out.stdout).unwrap();
    let events = tl["event_timeline"].as_array().unwrap();
    let postings = tl["posting_timeline"].as_array().unwrap();
    assert_eq!(events[0]["commit_oid"], commit2_oid);
    assert_eq!(events[1]["commit_oid"], commit1_oid);
    assert_eq!(postings[0]["commit_oid"], commit1_oid);
    assert_eq!(postings[0]["effective"], false);
    assert_eq!(postings[0]["corrected_by"], json!([commit2_oid]));
    assert_eq!(
        postings[0]["extra_trailers"][0],
        json!(["X-Distro-Ticket", "AUD-42"])
    );
    assert_eq!(postings[1]["commit_oid"], commit2_oid);
    assert_eq!(postings[1]["effective"], true);

    // Export main markdown
    let exp_out = run_luoyin(&["--data-dir", data_s, "ledger", "export", short_id, "--json"]);
    assert!(exp_out.status.success());
    let exp: Value = serde_json::from_slice(&exp_out.stdout).unwrap();
    assert!(exp["export"]["markdown"]
        .as_str()
        .unwrap()
        .contains("Corrected amount: 250.00 EUR"));

    // 10. Ten-year native `git` ABI verification (zero luoyin binary needed!)
    let repo_dir = data_dir.join("ledgers").join("fin-audit");
    let git_id = Command::new("git")
        .args(["-C", repo_dir.to_str().unwrap(), "config", "--local", "--get", "ledger.id"])
        .output()
        .expect("run git config ledger.id");
    assert!(git_id.status.success());
    assert_eq!(String::from_utf8_lossy(&git_id.stdout).trim(), ledger_id);

    let git_lkm = Command::new("git")
        .args([
            "-C",
            repo_dir.to_str().unwrap(),
            "config",
            "--local",
            "--get",
            "ledger.lastKnownMain",
        ])
        .output()
        .expect("run git config ledger.lastKnownMain");
    assert!(git_lkm.status.success());
    assert_eq!(String::from_utf8_lossy(&git_lkm.stdout).trim(), commit2_oid);

    let git_log = Command::new("git")
        .args([
            "-C",
            repo_dir.to_str().unwrap(),
            "log",
            "--first-parent",
            "-n",
            "2",
            "--format=%B",
            "main",
        ])
        .output()
        .expect("run git log");
    assert!(git_log.status.success());
    let log_text = String::from_utf8_lossy(&git_log.stdout);
    assert!(log_text.contains("Posting-Kind: entry"));
    assert!(log_text.contains("Posting-Kind: correction"));
    assert!(log_text.contains(&format!("Corrects-Commit: {commit1_oid}")));
    assert!(log_text.contains("Confirmed-By: chief-reviewer"));
    assert!(log_text.contains("Session-Ref: sess-cli-audit-1"));
    assert!(log_text.contains("X-Distro-Ticket: AUD-42"));
    assert!(log_text.contains("Verified-Report-Sha256: "));

    // Verify native git notes via both branch HEAD OID and `<merge_commit>^2` syntax documented in INVARIANTS.md.
    for rev in [branch_head.as_str(), &format!("{commit1_oid}^2")] {
        let git_note = Command::new("git")
            .args([
                "-C",
                repo_dir.to_str().unwrap(),
                "notes",
                "--ref=verify",
                "show",
                rev,
            ])
            .output()
            .expect("run git notes show");
        assert!(git_note.status.success(), "git notes show {rev} failed");
        let note_json: Value = serde_json::from_slice(&git_note.stdout).unwrap();
        assert_eq!(note_json["overall_status"], "PASS");
    }
}

#[test]
fn cli_source_inspection_and_headless_chat_json_and_stream_json() {
    let tmp = TempDir::new("chat_source");
    let data_dir = tmp.path().join("data");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("notes.txt"), "Line one\nLine two\n").unwrap();

    let data_s = data_dir.to_str().unwrap();
    let src_s = source_dir.to_str().unwrap();

    // Source list & read
    let ls = run_luoyin(&["--source-dir", src_s, "source", "list", "--json"]);
    assert!(ls.status.success());
    let ls_json: Value = serde_json::from_slice(&ls.stdout).unwrap();
    assert_eq!(ls_json["files"], json!(["notes.txt"]));

    let rd = run_luoyin(&[
        "--source-dir",
        src_s,
        "source",
        "read",
        "notes.txt",
        "--start-line",
        "1",
        "--end-line",
        "2",
        "--json",
    ]);
    assert!(rd.status.success());
    let rd_json: Value = serde_json::from_slice(&rd.stdout).unwrap();
    assert_eq!(rd_json["source"]["lines"].as_array().unwrap().len(), 2);

    // Chat --json
    let ch_json = run_luoyin(&[
        "--data-dir",
        data_s,
        "--provider",
        "mock",
        "chat",
        "hello luoyin",
        "--session",
        "sess-cli-json",
        "--json",
    ]);
    assert!(ch_json.status.success());
    let cj: Value = serde_json::from_slice(&ch_json.stdout).unwrap();
    assert_eq!(cj["ok"], true);
    assert_eq!(cj["session_id"], "sess-cli-json");
    assert!(cj["content"].as_str().unwrap().contains("hello luoyin"));
    assert!(data_dir.join("transcripts").join("sess-cli-json.jsonl").is_file());

    // Chat --stream-json (NDJSON)
    let ch_ndjson = run_luoyin(&[
        "--data-dir",
        data_s,
        "--provider",
        "mock",
        "chat",
        "stream check",
        "--session",
        "sess-cli-stream",
        "--stream-json",
    ]);
    assert!(ch_ndjson.status.success());
    let stdout = String::from_utf8_lossy(&ch_ndjson.stdout);
    let events: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid NDJSON event"))
        .collect();
    assert!(events.iter().any(|e| e["type"] == "content_delta"));
    assert!(events.iter().any(|e| e["type"] == "done"));
}

#[test]
fn cli_serve_ephemeral_port_zero_handshake_and_error_exit_codes() {
    let tmp = TempDir::new("serve_and_err");
    let data_dir = tmp.path().join("data");
    let data_s = data_dir.to_str().unwrap();

    // Error exit codes: invalid ID -> 2, missing valid UUID -> 6, bad trailer -> 2
    let bad_id = run_luoyin(&["--data-dir", data_s, "ledger", "show", "bad-id!", "--json"]);
    assert_eq!(bad_id.status.code(), Some(2));

    let not_found = run_luoyin(&[
        "--data-dir",
        data_s,
        "ledger",
        "show",
        "00000000-0000-4000-8000-000000000000",
        "--json",
    ]);
    assert_eq!(not_found.status.code(), Some(6));

    let bad_trailer = run_luoyin(&[
        "--data-dir",
        data_s,
        "merge",
        "--ledger",
        "00000000-0000-4000-8000-000000000000",
        "--branch",
        "b1",
        "--kind",
        "entry",
        "--occurred-at",
        "2026-06-01T00:00:00Z",
        "--subject",
        "bad",
        "--trailer",
        "MISSING_EQUALS",
        "--json",
    ]);
    assert_eq!(bad_trailer.status.code(), Some(2));

    // `luoyin serve --port 0` emits handshake line
    let mut child = Command::new(bin_path())
        .args(["--data-dir", data_s, "--provider", "mock", "serve", "--port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn luoyin serve");

    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        if reader.read_line(&mut line).is_ok() {
            let _ = tx.send(line);
        }
    });
    let line = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("handshake line");
    assert!(
        line.trim().starts_with("luoyind listening on http://127.0.0.1:"),
        "unexpected handshake: {line}"
    );
    let _ = child.kill();
    let _ = child.wait();
}
