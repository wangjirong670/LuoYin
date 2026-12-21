use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use luoyin_daemon::{
    DaemonConfig, DaemonEngine, DaemonState, EchoMockProvider, SESSION_ID_HEADER, build_router,
};
use luoyin_ledger::{
    CheckKind, CheckResult, CheckStatus, CustomCheckHandler, GatePolicy, GatePolicyContext,
    SourceRoot,
};
use luoyin_runtime::{
    ChatMessage, ChatRequestOptions, FinishReason, MockProvider, MockTurnScript, Provider,
    StreamEvent, ToolCall, ToolCallFunction, ToolDefinitionSpec,
};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn fresh_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("luoyin-daemon-e2e-{label}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_http_client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap()
}

async fn spawn_daemon(engine: Arc<DaemonEngine>) -> (SocketAddr, JoinHandle<()>) {
    let state = DaemonState::from_engine(engine);
    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, handle)
}

fn parse_sse_events(body: &str) -> Vec<StreamEvent> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| serde_json::from_str::<StreamEvent>(s).expect("valid SSE StreamEvent JSON"))
        .collect()
}

#[tokio::test]
async fn health_status_read_only_and_local_cors_policy() {
    let data_dir = fresh_temp_dir("ro_cors");
    let ledgers_dir = data_dir.join("ledgers");
    let transcripts_dir = data_dir.join("transcripts");
    assert!(!ledgers_dir.exists());
    assert!(!transcripts_dir.exists());

    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        Arc::new(EchoMockProvider),
    );
    let (addr, handle) = spawn_daemon(engine).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // GET /api/health
    let health_resp = http.get(format!("{base}/api/health")).send().await.unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health: Value = health_resp.json().await.unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["provider"], "mock");
    assert_eq!(health["abi_version"], luoyin_daemon::LEDGER_ABI_VERSION);
    assert_eq!(health["data_dir_configured"], true);

    // GET /api/workspace/status & GET /api/ledgers & GET /api/sessions must NEVER create dirs
    let st: Value = http
        .get(format!("{base}/api/workspace/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["ok"], true);
    assert_eq!(st["ledger_count"], 0);

    let ledgers: Value = http
        .get(format!("{base}/api/ledgers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ledgers["ledgers"].as_array().unwrap().len(), 0);

    let sessions: Value = http
        .get(format!("{base}/api/sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 0);

    assert!(!ledgers_dir.exists(), "read-only endpoints must not create ledgers/");
    assert!(
        !transcripts_dir.exists(),
        "read-only endpoints must not create transcripts/"
    );

    // Allowed local CORS origins (loopback + tauri)
    for allowed in ["http://localhost:5173", "tauri://localhost"] {
        let resp = http
            .get(format!("{base}/api/health"))
            .header("Origin", allowed)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some(allowed)
        );
        assert_eq!(
            resp.headers()
                .get("access-control-expose-headers")
                .and_then(|v| v.to_str().ok()),
            Some(SESSION_ID_HEADER)
        );
    }

    // Disallowed external origin must receive no CORS allow header (never `*`)
    let blocked = http
        .get(format!("{base}/api/health"))
        .header("Origin", "https://untrusted.example.com")
        .send()
        .await
        .unwrap();
    assert!(blocked.headers().get("access-control-allow-origin").is_none());

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn ledger_branch_preview_three_light_toctou_and_dual_timeline_lifecycle() {
    let data_dir = fresh_temp_dir("lifecycle_data");
    let source_dir = fresh_temp_dir("lifecycle_src");
    let src_file = source_dir.join("invoice.txt");
    fs::write(&src_file, "Line 1: Total due is 125.50 USD.\nLine 2: Approved.\n").unwrap();

    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            source_dir: Some(source_dir.clone()),
            ..DaemonConfig::default()
        },
        Arc::new(EchoMockProvider),
    );
    let (addr, handle) = spawn_daemon(engine).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // 1. Create ledger + lookup bounds (invalid format 400, missing valid UUID 404, unique prefix 200)
    let created_resp = http
        .post(format!("{base}/api/ledgers"))
        .json(&json!({ "name": "audit-2026" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created_resp.status(), StatusCode::CREATED);
    let created: Value = created_resp.json().await.unwrap();
    let ledger_id = created["ledger"]["ledger_id"].as_str().unwrap().to_string();
    let initial_main_head = created["ledger"]["main_head"].as_str().unwrap().to_string();

    let bad_id = http
        .get(format!("{base}/api/ledgers/not-a-valid-id/timeline"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);

    let missing_id = http
        .get(format!(
            "{base}/api/ledgers/00000000-0000-4000-8000-000000000000/timeline"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_id.status(), StatusCode::NOT_FOUND);

    let prefix_detail = http
        .get(format!("{base}/api/ledgers/{}", &ledger_id[..8]))
        .send()
        .await
        .unwrap();
    assert_eq!(prefix_detail.status(), StatusCode::OK);

    // 2. Create working branch; reject writing/deleting protected `main`
    let br_resp = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches"))
        .json(&json!({ "name": "draft-1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(br_resp.status(), StatusCode::CREATED);

    let write_main = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches/main/files"))
        .json(&json!({ "path": "x.md", "content": "illegal" }))
        .send()
        .await
        .unwrap();
    assert_eq!(write_main.status(), StatusCode::BAD_REQUEST);

    let del_main = http
        .delete(format!("{base}/api/ledgers/{ledger_id}/branches/main"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_main.status(), StatusCode::BAD_REQUEST);

    // 3. Write file on draft-1 & save failing proposal -> red light 422
    let write_resp = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches/draft-1/files"))
        .json(&json!({
            "path": "entry.md",
            "content": "Total due: 125.50 USD\n",
            "message": "draft entry"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(write_resp.status(), StatusCode::OK);
    let branch_head = write_resp.json::<Value>().await.unwrap()["new_head_oid"]
        .as_str()
        .unwrap()
        .to_string();

    let put_bad_prop = http
        .put(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/proposal"
        ))
        .json(&json!({
            "kind": "entry",
            "occurred_at": "2026-03-10T10:00:00Z",
            "summary": "bad calc test",
            "claims": [
                {
                    "kind": "calc",
                    "id": "c-fail",
                    "expression": "100 + 25.5",
                    "expected_result": "999"
                }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_bad_prop.status(), StatusCode::OK);

    // Preview with run_verification=false MUST NOT write refs/notes/verify
    let dry_preview = http
        .post(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/preview"
        ))
        .json(&json!({ "run_verification": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(dry_preview.status(), StatusCode::OK);
    let note_missing = http
        .get(format!("{base}/api/ledgers/{ledger_id}/notes/{branch_head}"))
        .send()
        .await
        .unwrap();
    assert_eq!(note_missing.status(), StatusCode::NOT_FOUND);

    // Merge attempt with failing claim -> 422 verification_failed_blocked
    let merge_red = http
        .post(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/merge"
        ))
        .json(&json!({
            "expected_branch_head": branch_head,
            "expected_main_head": initial_main_head,
            "kind": "entry",
            "occurred_at": "2026-03-10T10:00:00Z",
            "subject": "must fail",
            "confirmed_by": "auditor",
            "acknowledge_unverified": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_red.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let red_body: Value = merge_red.json().await.unwrap();
    assert_eq!(red_body["code"], "verification_failed_blocked");
    assert_eq!(red_body["report"]["overall_status"], "FAIL");

    // 4. Unregistered custom claim -> yellow light 428 unverified_requires_ack
    let put_yellow_prop = http
        .put(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/proposal"
        ))
        .json(&json!({
            "kind": "entry",
            "occurred_at": "2026-03-10T10:00:00Z",
            "summary": "custom unregistered",
            "claims": [
                {
                    "kind": "custom",
                    "id": "cust-1",
                    "name": "unknown_rule",
                    "payload": { "v": 1 }
                }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_yellow_prop.status(), StatusCode::OK);

    let merge_yellow = http
        .post(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/merge"
        ))
        .json(&json!({
            "expected_branch_head": branch_head,
            "expected_main_head": initial_main_head,
            "kind": "entry",
            "occurred_at": "2026-03-10T10:00:00Z",
            "subject": "yellow without ack",
            "confirmed_by": "auditor",
            "acknowledge_unverified": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_yellow.status(), StatusCode::PRECONDITION_REQUIRED);
    let yellow_body: Value = merge_yellow.json().await.unwrap();
    assert_eq!(yellow_body["code"], "unverified_requires_ack");

    // 5. Valid verify_quote + calc -> preview with run_verification=true persists note
    let put_green_prop = http
        .put(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/proposal"
        ))
        .json(&json!({
            "kind": "entry",
            "occurred_at": "2026-03-10T10:00:00Z",
            "summary": "verified invoice entry",
            "claims": [
                {
                    "kind": "verify_quote",
                    "id": "q-1",
                    "rel_path": "invoice.txt",
                    "quote": "Total due is 125.50 USD."
                },
                {
                    "kind": "calc",
                    "id": "c-1",
                    "expression": "100 + 25.5",
                    "expected_result": "125.5"
                }
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_green_prop.status(), StatusCode::OK);

    let full_preview = http
        .post(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/preview"
        ))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(full_preview.status(), StatusCode::OK);
    let prev_json: Value = full_preview.json().await.unwrap();
    assert_eq!(prev_json["report"]["overall_status"], "PASS");

    let note_ok = http
        .get(format!("{base}/api/ledgers/{ledger_id}/notes/{branch_head}"))
        .send()
        .await
        .unwrap();
    assert_eq!(note_ok.status(), StatusCode::OK);
    assert_eq!(
        note_ok.json::<Value>().await.unwrap()["report"]["overall_status"],
        "PASS"
    );

    // 6. TOCTOU tampering on source file -> merge live re-verifies and blocks with 422!
    fs::write(&src_file, "Line 1: Total due is 999.00 USD.\n").unwrap();
    let merge_tampered = http
        .post(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/merge"
        ))
        .json(&json!({
            "expected_branch_head": branch_head,
            "expected_main_head": initial_main_head,
            "kind": "entry",
            "occurred_at": "2026-03-10T10:00:00Z",
            "subject": "tampered source",
            "confirmed_by": "auditor"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_tampered.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Restore source and seal onto main with X-<Distro>-* extension trailer
    fs::write(&src_file, "Line 1: Total due is 125.50 USD.\nLine 2: Approved.\n").unwrap();
    let merge_ok = http
        .post(format!(
            "{base}/api/ledgers/{ledger_id}/branches/draft-1/merge"
        ))
        .json(&json!({
            "expected_branch_head": branch_head,
            "expected_main_head": initial_main_head,
            "kind": "entry",
            "occurred_at": "2026-03-10T10:00:00Z",
            "subject": "seal invoice 1",
            "confirmed_by": "auditor",
            "session_ref": "sess-audit-1",
            "extra_trailers": [["X-Acme-Ticket", "INV-2026-001"]],
            "delete_branch": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_ok.status(), StatusCode::OK);
    let merged1: Value = merge_ok.json().await.unwrap();
    let commit1_oid = merged1["outcome"]["merge_commit_oid"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(merged1["outcome"]["branch_deleted"], true);

    // 7. Create second branch with EARLIER Occurred-At (correction of commit1) -> test dual timeline!
    http.post(format!("{base}/api/ledgers/{ledger_id}/branches"))
        .json(&json!({ "name": "corr-1" }))
        .send()
        .await
        .unwrap();
    let w2 = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches/corr-1/files"))
        .json(&json!({
            "path": "entry.md",
            "content": "Corrected Total due: 125.50 USD (backdated)\n"
        }))
        .send()
        .await
        .unwrap();
    let branch2_head = w2.json::<Value>().await.unwrap()["new_head_oid"]
        .as_str()
        .unwrap()
        .to_string();

    let merge2 = http
        .post(format!(
            "{base}/api/ledgers/{ledger_id}/branches/corr-1/merge"
        ))
        .json(&json!({
            "expected_branch_head": branch2_head,
            "expected_main_head": commit1_oid,
            "kind": "correction",
            "occurred_at": "2026-03-01T08:00:00Z",
            "corrects_commit": commit1_oid,
            "subject": "backdated correction",
            "confirmed_by": "auditor",
            "acknowledge_unverified": false
        }))
        .send()
        .await
        .unwrap();
    // 0-claim pure posting is UNVERIFIED without needing ack checkbox
    assert_eq!(merge2.status(), StatusCode::OK);
    let commit2_oid = merge2.json::<Value>().await.unwrap()["outcome"]["merge_commit_oid"]
        .as_str()
        .unwrap()
        .to_string();

    // Dual timeline: event_timeline sorts by Occurred-At (commit2 first), posting_timeline by posting order (commit1 first)
    let tl: Value = http
        .get(format!("{base}/api/ledgers/{ledger_id}/timeline"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let events = tl["event_timeline"].as_array().unwrap();
    let postings = tl["posting_timeline"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(postings.len(), 2);
    assert_eq!(events[0]["commit_oid"], commit2_oid);
    assert_eq!(events[1]["commit_oid"], commit1_oid);
    assert_eq!(postings[0]["commit_oid"], commit1_oid);
    assert_eq!(postings[1]["commit_oid"], commit2_oid);
    assert_eq!(
        postings[0]["extra_trailers"][0],
        json!(["X-Acme-Ticket", "INV-2026-001"])
    );
    assert_eq!(postings[0]["effective"], false);
    assert_eq!(postings[0]["corrected_by"], json!([commit2_oid]));
    assert_eq!(postings[1]["effective"], true);

    // Export main markdown
    let exp: Value = http
        .get(format!("{base}/api/ledgers/{ledger_id}/export"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(exp["ok"], true);
    assert_eq!(exp["file_count"], 1);
    assert!(exp["markdown"]
        .as_str()
        .unwrap()
        .contains("Corrected Total due: 125.50 USD"));

    // Create and delete a scratch branch
    let scratch = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches"))
        .json(&json!({ "name": "scratch-tmp" }))
        .send()
        .await
        .unwrap();
    assert_eq!(scratch.status(), StatusCode::CREATED);
    let del_scratch = http
        .delete(format!(
            "{base}/api/ledgers/{ledger_id}/branches/scratch-tmp"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(del_scratch.status(), StatusCode::OK);

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&source_dir);
}

struct EvenNumberEvaluator;

impl CustomCheckHandler for EvenNumberEvaluator {
    fn evaluate_custom(
        &self,
        id: &str,
        _name: &str,
        _source_rel_path: Option<&str>,
        payload: &Value,
        _source_root: Option<&SourceRoot>,
    ) -> CheckResult {
        let n = payload.get("n").and_then(Value::as_i64).unwrap_or(-1);
        let status = if n % 2 == 0 {
            CheckStatus::Pass
        } else {
            CheckStatus::Fail
        };
        CheckResult {
            spec_id: id.to_string(),
            kind: CheckKind::Custom,
            status,
            detail: format!("n={n}"),
            source_rel_path: None,
            source_sha256: None,
            context_excerpt: None,
        }
    }
}

struct RequireApprovalTrailerPolicy {
    called: Arc<AtomicBool>,
}

impl GatePolicy for RequireApprovalTrailerPolicy {
    fn check_merge(&self, ctx: &GatePolicyContext<'_>) -> Result<(), String> {
        self.called.store(true, Ordering::SeqCst);
        let has_approval = ctx
            .request
            .extra_trailers
            .iter()
            .any(|(k, v)| k == "X-Acme-Approval" && !v.trim().is_empty());
        if has_approval {
            Ok(())
        } else {
            Err("missing X-Acme-Approval trailer".to_string())
        }
    }
}

#[tokio::test]
async fn kernel_slots_custom_evaluator_and_restrict_only_gate_policy_over_http() {
    let data_dir = fresh_temp_dir("slots");
    let policy_called = Arc::new(AtomicBool::new(false));
    let engine = DaemonEngine::with_extensions(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        Arc::new(EchoMockProvider),
        vec![("even_check".to_string(), Arc::new(EvenNumberEvaluator))],
        Arc::new(RequireApprovalTrailerPolicy {
            called: Arc::clone(&policy_called),
        }),
        Vec::new(),
    );
    let (addr, handle) = spawn_daemon(engine).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    let created: Value = http
        .post(format!("{base}/api/ledgers"))
        .json(&json!({ "name": "policy-test" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ledger_id = created["ledger"]["ledger_id"].as_str().unwrap().to_string();
    let main_head = created["ledger"]["main_head"].as_str().unwrap().to_string();

    http.post(format!("{base}/api/ledgers/{ledger_id}/branches"))
        .json(&json!({ "name": "b1" }))
        .send()
        .await
        .unwrap();
    let branch_head = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches/b1/files"))
        .json(&json!({ "path": "doc.md", "content": "v1\n" }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["new_head_oid"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Custom evaluator returns FAIL (odd n=3) -> kernel blocks 422 BEFORE GatePolicy runs!
    http.put(format!("{base}/api/ledgers/{ledger_id}/branches/b1/proposal"))
        .json(&json!({
            "kind": "entry",
            "occurred_at": "2026-04-01T00:00:00Z",
            "summary": "odd check",
            "claims": [
                { "kind": "custom", "id": "e-1", "name": "even_check", "payload": { "n": 3 } }
            ]
        }))
        .send()
        .await
        .unwrap();

    let red = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches/b1/merge"))
        .json(&json!({
            "expected_branch_head": branch_head,
            "expected_main_head": main_head,
            "kind": "entry",
            "occurred_at": "2026-04-01T00:00:00Z",
            "subject": "odd blocked",
            "confirmed_by": "op",
            "extra_trailers": [["X-Acme-Approval", "SIG-1"]]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(red.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        !policy_called.load(Ordering::SeqCst),
        "GatePolicy must NOT run when kernel red-light blocks"
    );

    // 2. Fix custom evaluator to PASS (even n=4), omit approval trailer -> GatePolicy blocks 403!
    http.put(format!("{base}/api/ledgers/{ledger_id}/branches/b1/proposal"))
        .json(&json!({
            "kind": "entry",
            "occurred_at": "2026-04-01T00:00:00Z",
            "summary": "even check",
            "claims": [
                { "kind": "custom", "id": "e-1", "name": "even_check", "payload": { "n": 4 } }
            ]
        }))
        .send()
        .await
        .unwrap();

    let denied = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches/b1/merge"))
        .json(&json!({
            "expected_branch_head": branch_head,
            "expected_main_head": main_head,
            "kind": "entry",
            "occurred_at": "2026-04-01T00:00:00Z",
            "subject": "missing approval",
            "confirmed_by": "op"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(denied.json::<Value>().await.unwrap()["code"], "policy_denied");
    assert!(policy_called.load(Ordering::SeqCst));

    // 3. Include approval trailer -> succeeds 200 OK
    let ok = http
        .post(format!("{base}/api/ledgers/{ledger_id}/branches/b1/merge"))
        .json(&json!({
            "expected_branch_head": branch_head,
            "expected_main_head": main_head,
            "kind": "entry",
            "occurred_at": "2026-04-01T00:00:00Z",
            "subject": "approved entry",
            "confirmed_by": "op",
            "extra_trailers": [["X-Acme-Approval", "SIG-OK"]]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn source_mounts_http_crud_context_and_error_bounds() {
    let data_dir = fresh_temp_dir("src_mounts_data");
    let src_dir = fresh_temp_dir("src_mounts_dir");
    fs::write(src_dir.join("spec.md"), "Alpha line\nBeta line\n").unwrap();

    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        Arc::new(EchoMockProvider),
    );
    let (addr, handle) = spawn_daemon(engine).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    let add_ok = http
        .post(format!("{base}/api/sources/mounts"))
        .json(&json!({ "path": src_dir.to_string_lossy(), "alias": "specs" }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_ok.status(), StatusCode::CREATED);
    let added: Value = add_ok.json().await.unwrap();
    assert_eq!(added["mount"]["alias"], "specs");
    assert_eq!(added["mount"]["file_count"], 1);

    let list: Value = http
        .get(format!("{base}/api/sources"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["configured"], true);
    assert!(list["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str() == Some("source:specs/spec.md")));

    let ctx: Value = http
        .get(format!(
            "{base}/api/sources/context?rel_path=source:specs/spec.md&start_line=1&end_line=2"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ctx["ok"], true);
    assert_eq!(ctx["lines"].as_array().unwrap().len(), 2);
    assert!(!ctx["sha256"].as_str().unwrap().is_empty());

    // Reject nonexistent dir
    let add_bad = http
        .post(format!("{base}/api/sources/mounts"))
        .json(&json!({
            "path": data_dir.join("no-such-dir").to_string_lossy(),
            "alias": "bad"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_bad.status(), StatusCode::BAD_REQUEST);

    // Delete & delete again -> 200 then 404
    let rm1 = http
        .delete(format!("{base}/api/sources/mounts/specs"))
        .send()
        .await
        .unwrap();
    assert_eq!(rm1.status(), StatusCode::OK);
    let rm2 = http
        .delete(format!("{base}/api/sources/mounts/specs"))
        .send()
        .await
        .unwrap();
    assert_eq!(rm2.status(), StatusCode::NOT_FOUND);

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&src_dir);
}

#[tokio::test]
async fn operator_instructions_get_put_clear_and_no_hot_reload_prompt_cache() {
    // Without data_dir: PUT /api/operator returns 503
    let engine_no_dir = DaemonEngine::new(DaemonConfig::default(), Arc::new(EchoMockProvider));
    let (addr0, handle0) = spawn_daemon(engine_no_dir).await;
    let http = test_http_client();
    let put_503 = http
        .put(format!("http://{addr0}/api/operator"))
        .json(&json!({ "content": "Use concise bullet points." }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_503.status(), StatusCode::SERVICE_UNAVAILABLE);
    handle0.abort();

    // With data_dir: test Prompt Cache stability across OPERATOR.md edits
    let data_dir = fresh_temp_dir("operator_cache");
    let mock = Arc::new(MockProvider::from_scripts([
        MockTurnScript::text("turn-1"),
        MockTurnScript::text("turn-2"),
        MockTurnScript::text("turn-new-session"),
    ]));
    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        mock.clone(),
    );
    let (addr, handle) = spawn_daemon(engine).await;
    let base = format!("http://{addr}");

    // Initial operator content v1
    let put1 = http
        .put(format!("{base}/api/operator"))
        .json(&json!({ "content": "PREF_V1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put1.status(), StatusCode::OK);
    assert_eq!(
        put1.json::<Value>().await.unwrap()["requires_new_session"],
        true
    );

    // Session A turn 1 captures PREF_V1
    let r1 = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "hi", "session_id": "sess-a", "enable_tools": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let _ = r1.text().await.unwrap();

    // Update OPERATOR.md to PREF_V2 on disk
    let put2 = http
        .put(format!("{base}/api/operator"))
        .json(&json!({ "content": "PREF_V2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put2.status(), StatusCode::OK);

    // Session A turn 2 MUST keep byte-identical static prefix (PREF_V1, NOT hot-reloaded)
    let r2 = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "again", "session_id": "sess-a", "enable_tools": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let _ = r2.text().await.unwrap();

    // Session B starts fresh -> picks up PREF_V2
    let r3 = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "fresh", "session_id": "sess-b", "enable_tools": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let _ = r3.text().await.unwrap();

    let recorded = mock.recorded_requests();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].messages[0].content, recorded[1].messages[0].content);
    assert!(recorded[0].messages[0].content.contains("PREF_V1"));
    assert!(!recorded[1].messages[0].content.contains("PREF_V2"));
    assert!(recorded[2].messages[0].content.contains("PREF_V2"));

    // Clear OPERATOR.md
    let cleared: Value = http
        .put(format!("{base}/api/operator"))
        .json(&json!({ "content": "   " }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared["cleared"], true);
    assert_eq!(cleared["exists"], false);

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn chat_sse_tool_loop_rebind_sessions_and_ring3_isolation() {
    let data_dir = fresh_temp_dir("chat_tools");
    let mock = Arc::new(MockProvider::from_scripts([
        MockTurnScript::tool_calls(vec![ToolCall {
            id: "call_1".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "ledger_workspace".to_string(),
                arguments: json!({
                    "action": "open_or_create_ledger",
                    "ledger_name": "agent-ledger"
                })
                .to_string(),
            },
        }]),
        MockTurnScript::tool_calls(vec![ToolCall {
            id: "call_1b".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "ledger_workspace".to_string(),
                arguments: json!({
                    "action": "create_branch",
                    "branch": "agent-draft"
                })
                .to_string(),
            },
        }]),
        MockTurnScript::tool_calls(vec![ToolCall {
            id: "call_2".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "ledger_write".to_string(),
                arguments: json!({
                    "path": "notes.md",
                    "content": "Drafted by agent.\n",
                    "message": "agent draft"
                })
                .to_string(),
            },
        }]),
        MockTurnScript::text("Draft created on working branch."),
    ]));

    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        mock.clone(),
    );
    let (addr, handle) = spawn_daemon(Arc::clone(&engine)).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    let resp = http
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "Create a ledger and write a draft.",
            "session_id": "sess-agent-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        resp.headers()
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no")
    );
    assert_eq!(
        resp.headers()
            .get(SESSION_ID_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("sess-agent-1")
    );

    let sse_body = resp.text().await.unwrap();
    let events = parse_sse_events(&sse_body);
    assert!(events.iter().any(|e| matches!(
        e,
        StreamEvent::ToolCallStarted { name, .. } if name == "ledger_write"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        StreamEvent::Done {
            finish_reason: FinishReason::Stop
        }
    )));

    // Verify Ring 0 MainGate was NEVER exposed to the LLM tool schema
    let reqs = mock.recorded_requests();
    for req in &reqs {
        for tool in &req.tools {
            assert!(
                !tool.function.name.contains("merge") && !tool.function.name.contains("main_gate"),
                "Ring 0 merge capability leaked into LLM tools: {}",
                tool.function.name
            );
        }
    }

    // Verify ledger was created, draft exists on `agent-draft`, and `main` remains untouched (empty)
    let ledgers: Value = http
        .get(format!("{base}/api/ledgers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let lid = ledgers["ledgers"][0]["ledger_id"]
        .as_str()
        .unwrap()
        .to_string();
    let main_files: Value = http
        .get(format!("{base}/api/ledgers/{lid}/branches/main/files"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(main_files["files"].as_array().unwrap().len(), 0);
    let draft_files: Value = http
        .get(format!("{base}/api/ledgers/{lid}/branches/agent-draft/files"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(draft_files["files"][0]["path"], "notes.md");

    // Verify JSONL transcript persisted, restorable, and deletable
    let sessions: Value = http
        .get(format!("{base}/api/sessions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sessions["sessions"], json!(["sess-agent-1"]));

    let transcript: Value = http
        .get(format!("{base}/api/sessions/sess-agent-1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(transcript["records"].as_array().unwrap().len() >= 4);

    let restored: Value = http
        .post(format!("{base}/api/sessions/sess-agent-1/restore"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(restored["ok"], true);

    // Explicit compaction appends a derived CompactionBoundary while preserving raw JSONL records
    let compact_resp = http
        .post(format!("{base}/api/sessions/compact"))
        .json(&json!({
            "session_id": "sess-agent-1",
            "instruction": "retain draft paths"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(compact_resp.status(), StatusCode::OK);
    let compact_json: Value = compact_resp.json().await.unwrap();
    assert_eq!(compact_json["ok"], true);
    // Re-read raw JSONL to confirm compaction never deletes raw audit records
    let after_compact: Value = http
        .get(format!("{base}/api/sessions/sess-agent-1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        after_compact["records"].as_array().unwrap().len()
            >= transcript["records"].as_array().unwrap().len()
    );

    let deleted: Value = http
        .delete(format!("{base}/api/sessions/sess-agent-1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted["deleted"], true);

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

struct BlockingOrPanickingProvider {
    started: Arc<Notify>,
    release: Arc<Notify>,
    cancelled_seen: Arc<AtomicBool>,
    should_panic: Arc<AtomicBool>,
}

impl Provider for BlockingOrPanickingProvider {
    fn name(&self) -> &'static str {
        "test-blocking"
    }

    fn stream_chat<'a>(
        &'a self,
        _messages: Vec<ChatMessage>,
        _tools: Vec<ToolDefinitionSpec>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        let cancelled_seen = Arc::clone(&self.cancelled_seen);
        let should_panic = self.should_panic.load(Ordering::SeqCst);
        Box::pin(async move {
            started.notify_waiters();
            if should_panic {
                panic!("simulated provider panic");
            }
            let _ = tx
                .send(StreamEvent::ContentDelta {
                    text: "partial".to_string(),
                })
                .await;
            tokio::select! {
                _ = cancel.cancelled() => {
                    cancelled_seen.store(true, Ordering::SeqCst);
                    let _ = tx.send(StreamEvent::Interrupted { reason: "cancelled".into() }).await;
                }
                _ = release.notified() => {
                    let _ = tx.send(StreamEvent::ContentDelta { text: "-done".into() }).await;
                    let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
                }
            }
        })
    }
}

#[tokio::test]
async fn chat_concurrency_409_stream_drop_cancel_panic_guard_and_reset_epoch() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cancelled_seen = Arc::new(AtomicBool::new(false));
    let should_panic = Arc::new(AtomicBool::new(false));

    let provider = Arc::new(BlockingOrPanickingProvider {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        cancelled_seen: Arc::clone(&cancelled_seen),
        should_panic: Arc::clone(&should_panic),
    });
    let engine = DaemonEngine::new(DaemonConfig::default(), provider);
    let (addr, handle) = spawn_daemon(Arc::clone(&engine)).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // 1. Empty message -> 400 and session stays unlocked
    let empty = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "   " }))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    assert!(!engine.is_turn_active());

    // 2. Active turn blocks concurrent second chat with 409 CONFLICT
    let first_fut = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "hold" }))
        .send();
    let first_resp = first_fut.await.unwrap();
    assert_eq!(first_resp.status(), StatusCode::OK);
    // Wait until provider is actively blocked
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .ok();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let conflict = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "concurrent" }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(
        conflict.json::<Value>().await.unwrap()["code"],
        "turn_already_active"
    );

    // 3. Dropping the SSE response triggers StreamDropGuard -> immediate cancel & unlock
    drop(first_resp);
    for _ in 0..40 {
        if !engine.is_turn_active() && cancelled_seen.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(cancelled_seen.load(Ordering::SeqCst));
    assert!(!engine.is_turn_active());

    // 4. Provider panic MUST NOT deadlock session (TurnReleaseGuard releases immediately)
    should_panic.store(true, Ordering::SeqCst);
    let panic_resp = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "trigger panic" }))
        .send()
        .await
        .unwrap();
    let _ = panic_resp.text().await;
    for _ in 0..40 {
        if !engine.is_turn_active() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !engine.is_turn_active(),
        "session must unlock after provider panic"
    );

    // 5. /api/reset cancels active turn, increments epoch, and blocks stale history writes
    should_panic.store(false, Ordering::SeqCst);
    cancelled_seen.store(false, Ordering::SeqCst);
    let epoch_before = engine.session_epoch();
    let inflight = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "stale turn" }))
        .send()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let reset_resp = http
        .post(format!("{base}/api/reset"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(reset_resp.status(), StatusCode::OK);
    assert_eq!(engine.session_epoch(), epoch_before + 1);

    let _ = inflight.text().await;
    assert!(!engine.is_turn_active());
    assert!(
        engine.history_snapshot().is_empty(),
        "stale turn must not write into reset epoch"
    );

    handle.abort();
}

#[tokio::test]
async fn attachments_upload_download_and_observation_domain_isolation() {
    let data_dir = fresh_temp_dir("attachments");
    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        Arc::new(EchoMockProvider),
    );
    let (addr, handle) = spawn_daemon(engine).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // Empty attachment rejected with 400
    let empty_up = http
        .post(format!("{base}/api/attachments?filename=empty.png"))
        .body(Vec::<u8>::new())
        .send()
        .await
        .unwrap();
    assert_eq!(empty_up.status(), StatusCode::BAD_REQUEST);

    // Valid PNG upload
    let payload = b"\x89PNG\r\n\x1a\nfake-png-bytes".to_vec();
    let up = http
        .post(format!("{base}/api/attachments?filename=scan.png"))
        .header("content-type", "image/png")
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), StatusCode::OK);
    let up_json: Value = up.json().await.unwrap();
    assert_eq!(up_json["ok"], true);
    assert_eq!(up_json["observation_domain"], true);
    assert_eq!(up_json["verification_eligible"], false);
    assert_eq!(up_json["kind"], "image");
    let att_id = up_json["id"].as_str().unwrap().to_string();

    // Download returns exact bytes & mime
    let dl = http
        .get(format!("{base}/api/attachments/{att_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), StatusCode::OK);
    assert_eq!(
        dl.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(dl.bytes().await.unwrap().as_ref(), payload.as_slice());

    // Invalid ID 400 & nonexistent ID 404
    let bad_id = http
        .get(format!("{base}/api/attachments/bad.id.with.dots"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);
    let missing = http
        .get(format!("{base}/api/attachments/nonexistent-id-1234"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // Chat turn accepting attachment reference succeeds
    let chat = http
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "inspect this image",
            "attachments": [{ "id": att_id }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), StatusCode::OK);
    let events = parse_sse_events(&chat.text().await.unwrap());
    assert!(events.iter().any(|e| matches!(e, StreamEvent::Done { .. })));

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn luoyind_binary_serve_ephemeral_port_zero_handshake() {
    let data_dir = fresh_temp_dir("bin_serve");
    let bin_path = env!("CARGO_BIN_EXE_luoyind");

    let mut child = Command::new(bin_path)
        .args([
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--provider",
            "mock",
            "--data-dir",
            &data_dir.to_string_lossy(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn luoyind serve --port 0");

    let stdout = child.stdout.take().expect("stdout piped");
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        if reader.read_line(&mut line).is_ok() {
            let _ = tx.send(line);
        }
    });

    let line = tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .expect("luoyind startup handshake timed out")
        .expect("handshake line");
    let url = line
        .trim()
        .strip_prefix("luoyind listening on ")
        .expect("handshake prefix `luoyind listening on `");
    assert!(url.starts_with("http://127.0.0.1:"));

    let http = test_http_client();
    let health: Value = http
        .get(format!("{url}/api/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["provider"], "mock");

    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn delete_session_active_turn_conflict_returns_409_and_preserves_main_ledger() {
    let data_dir = fresh_temp_dir("del_busy_main");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cancelled_seen = Arc::new(AtomicBool::new(false));
    let should_panic = Arc::new(AtomicBool::new(false));

    let provider = Arc::new(BlockingOrPanickingProvider {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        cancelled_seen: Arc::clone(&cancelled_seen),
        should_panic: Arc::clone(&should_panic),
    });

    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        provider,
    );
    let (addr, handle) = spawn_daemon(Arc::clone(&engine)).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // Create a ledger + branch and seal a posting carrying `Session-Ref: sess-busy-1`
    let created: Value = http
        .post(format!("{base}/api/ledgers"))
        .json(&json!({ "name": "ledger-del-check" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let lid = created["ledger"]["ledger_id"].as_str().unwrap().to_string();
    let main_head = created["ledger"]["main_head"].as_str().unwrap().to_string();
    http.post(format!("{base}/api/ledgers/{lid}/branches"))
        .json(&json!({ "name": "b1" }))
        .send()
        .await
        .unwrap();
    let b_head = http
        .post(format!("{base}/api/ledgers/{lid}/branches/b1/files"))
        .json(&json!({ "path": "fact.md", "content": "immutable fact\n" }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["new_head_oid"]
        .as_str()
        .unwrap()
        .to_string();
    let merge_ok = http
        .post(format!("{base}/api/ledgers/{lid}/branches/b1/merge"))
        .json(&json!({
            "expected_branch_head": b_head,
            "expected_main_head": main_head,
            "kind": "entry",
            "occurred_at": "2026-05-01T00:00:00Z",
            "subject": "sealed fact",
            "confirmed_by": "op",
            "session_ref": "sess-busy-1",
            "delete_branch": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_ok.status(), StatusCode::OK);

    // Start an in-flight chat turn bound to this ledger+branch with `sess-busy-1`
    let http_bg = http.clone();
    let base_bg = base.clone();
    let lid_bg = lid.clone();
    let chat_task = tokio::spawn(async move {
        let resp = http_bg
            .post(format!("{base_bg}/api/chat"))
            .json(&json!({
                "message": "working on it",
                "ledger_id": lid_bg,
                "branch": "b1",
                "session_id": "sess-busy-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.text().await.unwrap()
    });

    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("provider started");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let transcript_path = engine
        .transcript_store()
        .unwrap()
        .session_path("sess-busy-1")
        .unwrap();
    assert!(transcript_path.is_file());

    // 1. Deleting while active turn is running MUST return 409 active_turn_conflict and preserve file
    let del_busy = http
        .delete(format!("{base}/api/sessions/sess-busy-1"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_busy.status(), StatusCode::CONFLICT);
    let busy_err: Value = del_busy.json().await.unwrap();
    assert_eq!(busy_err["code"], "active_turn_conflict");
    assert!(transcript_path.is_file());

    // Release active turn
    release.notify_waiters();
    let _ = chat_task.await.unwrap();

    // 2. Deleting with 8-char ledger_id prefix succeeds and clears both file and in-memory slot
    let prefix = &lid[..8];
    let del_ok = http
        .delete(format!(
            "{base}/api/sessions/sess-busy-1?ledger_id={prefix}&branch=b1"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(del_ok.status(), StatusCode::OK);
    assert!(!transcript_path.exists());
    assert!(
        engine
            .session_history_snapshot(Some(prefix), Some("b1"), "sess-busy-1")
            .is_empty()
    );

    // 3. Main ledger files and `Session-Ref` trailer remain intact after out-of-repo transcript deletion
    let main_files: Value = http
        .get(format!("{base}/api/ledgers/{lid}/branches/main/files"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(main_files["files"][0]["path"], "fact.md");
    let detail: Value = http
        .get(format!("{base}/api/ledgers/{lid}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        detail["ledger"]["main_history"][0]["trailers"]["session_ref"],
        "sess-busy-1"
    );

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

struct ReasoningAndErrorProvider {
    fail_second: Arc<AtomicBool>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    seen_messages: Arc<std::sync::Mutex<Vec<Vec<ChatMessage>>>>,
}

impl Provider for ReasoningAndErrorProvider {
    fn name(&self) -> &'static str {
        "reasoning-error-mock"
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        _tools: Vec<ToolDefinitionSpec>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        let fail_second = self.fail_second.load(Ordering::SeqCst);
        self.seen_messages
            .lock()
            .unwrap()
            .push(messages);
        Box::pin(async move {
            if idx == 1 && fail_second {
                let _ = tx
                    .send(StreamEvent::Error {
                        message: "upstream transient 502".to_string(),
                    })
                    .await;
                return;
            }
            let _ = tx
                .send(StreamEvent::ReasoningDelta {
                    text: "SECRET_CHAIN_OF_THOUGHT".to_string(),
                })
                .await;
            let _ = tx
                .send(StreamEvent::ContentDelta {
                    text: format!("formal-reply-{idx}"),
                })
                .await;
            let _ = tx
                .send(StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                })
                .await;
        })
    }
}

#[tokio::test]
async fn reasoning_excluded_from_formal_history_error_preserves_prior_and_sessions_isolated() {
    let data_dir = fresh_temp_dir("reason_iso");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(ReasoningAndErrorProvider {
        fail_second: Arc::new(AtomicBool::new(true)),
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        seen_messages: Arc::clone(&seen),
    });
    let mut cfg = DaemonConfig {
        data_dir: Some(data_dir.clone()),
        ..DaemonConfig::default()
    };
    cfg.agent.compact_keep_recent = 2;

    let engine = DaemonEngine::new(cfg, provider);
    let (addr, handle) = spawn_daemon(Arc::clone(&engine)).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // Turn 0 (sess-1): emits ReasoningDelta + ContentDelta
    let r0 = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "hello-0", "session_id": "sess-1", "enable_tools": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r0.status(), StatusCode::OK);
    let ev0 = parse_sse_events(&r0.text().await.unwrap());
    assert!(ev0
        .iter()
        .any(|e| matches!(e, StreamEvent::ReasoningDelta { text } if text.contains("SECRET"))));

    // Turn 1 (sess-1): upstream emits Error -> MUST preserve Turn 0 history and unlock immediately
    let r1 = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "will-fail", "session_id": "sess-1", "enable_tools": false }))
        .send()
        .await
        .unwrap();
    let ev1 = parse_sse_events(&r1.text().await.unwrap());
    assert!(ev1.iter().any(|e| matches!(e, StreamEvent::Error { .. })));
    assert!(!engine.is_turn_active());

    // Turn 2 (sess-1): succeeds; upstream MUST see Turn 0 formal content (NO reasoning, NO failed Turn 1)
    let r2 = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "hello-2", "session_id": "sess-1", "enable_tools": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let _ = r2.text().await.unwrap();

    // Turn 3 (sess-2): isolated session MUST NOT see sess-1 history
    let r3 = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "other-session", "session_id": "sess-2", "enable_tools": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let _ = r3.text().await.unwrap();

    let recorded = seen.lock().unwrap().clone();
    assert_eq!(recorded.len(), 4);
    let turn2_msgs = &recorded[2];
    assert!(
        turn2_msgs.iter().any(|m| m.content.contains("formal-reply-0")),
        "prior turn 0 formal reply must be preserved"
    );
    assert!(
        turn2_msgs.iter().all(|m| !m.content.contains("SECRET_CHAIN_OF_THOUGHT")),
        "reasoning must never pollute formal assistant history"
    );
    assert!(
        turn2_msgs.iter().all(|m| !m.content.contains("will-fail")),
        "errored turn must not pollute history"
    );
    let turn3_msgs = &recorded[3];
    assert!(
        turn3_msgs.iter().all(|m| !m.content.contains("hello-0")),
        "sess-2 must be isolated from sess-1"
    );

    // Explicit compaction on sess-1 (which now has 4 non-system messages > keep_recent=2)
    let before_tr: Value = http
        .get(format!("{base}/api/sessions/sess-1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let before_len = before_tr["records"].as_array().unwrap().len();

    let compact: Value = http
        .post(format!("{base}/api/sessions/compact"))
        .json(&json!({ "session_id": "sess-1", "instruction": "keep key facts" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(compact["ok"], true);
    assert_eq!(compact["compacted"], true);
    assert_eq!(compact["epoch"], 1);
    assert!(compact["summary"].as_str().unwrap().contains("keep key facts"));

    let after_tr: Value = http
        .get(format!("{base}/api/sessions/sess-1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let after_recs = after_tr["records"].as_array().unwrap();
    assert_eq!(after_recs.len(), before_len + 1);
    assert_eq!(after_recs.last().unwrap()["type"], "compaction_boundary");

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn dynamic_source_mount_without_data_dir_enables_tools_automatically() {
    let src_dir = fresh_temp_dir("dyn_mount_tools");
    fs::write(src_dir.join("policy.txt"), "Rule A: Must verify.\n").unwrap();

    let mock = Arc::new(MockProvider::from_scripts([MockTurnScript::text(
        "inspected",
    )]));
    // Notice: BOTH data_dir and source_dir are None initially!
    let engine = DaemonEngine::new(DaemonConfig::default(), mock.clone());
    let (addr, handle) = spawn_daemon(engine).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // Dynamically mount a read-only source directory via HTTP
    let add = http
        .post(format!("{base}/api/sources/mounts"))
        .json(&json!({ "path": src_dir.to_string_lossy(), "alias": "dyn" }))
        .send()
        .await
        .unwrap();
    assert_eq!(add.status(), StatusCode::CREATED);

    // Send /api/chat without explicitly setting enable_tools -> tools MUST be enabled automatically!
    let chat = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "check mounted source" }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), StatusCode::OK);
    let _ = chat.text().await.unwrap();

    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs[0].tools.iter().any(|t| t.function.name == "verify_quote"),
        "verify_quote must be registered when dynamic source mounts exist"
    );

    handle.abort();
    let _ = fs::remove_dir_all(&src_dir);
}

#[tokio::test]
async fn rebind_session_compact_finds_rebound_slot_by_session_id() {
    let data_dir = fresh_temp_dir("rebind_compact");
    let mock = Arc::new(MockProvider::from_scripts([
        MockTurnScript::tool_calls(vec![ToolCall {
            id: "c1".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "ledger_workspace".to_string(),
                arguments: json!({
                    "action": "open_or_create_ledger",
                    "ledger_name": "rebound-ledger"
                })
                .to_string(),
            },
        }]),
        MockTurnScript::tool_calls(vec![ToolCall {
            id: "c2".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "ledger_workspace".to_string(),
                arguments: json!({
                    "action": "create_branch",
                    "branch": "b-rebound"
                })
                .to_string(),
            },
        }]),
        MockTurnScript::text("rebound complete"),
    ]));

    let mut cfg = DaemonConfig {
        data_dir: Some(data_dir.clone()),
        ..DaemonConfig::default()
    };
    cfg.agent.compact_keep_recent = 2;

    let engine = DaemonEngine::new(cfg, mock);
    let (addr, handle) = spawn_daemon(engine).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    let r = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "setup ledger", "session_id": "sess-rebound" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = r.text().await.unwrap();

    // Compact using ONLY session_id (without needing to manually specify the newly rebound ledger/branch)
    let compact: Value = http
        .post(format!("{base}/api/sessions/compact"))
        .json(&json!({ "session_id": "sess-rebound" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(compact["ok"], true);
    assert_eq!(
        compact["compacted"], true,
        "compact must locate the rebound session slot"
    );
    assert!(compact["folded_messages"].as_u64().unwrap() >= 1);

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn daemon_reloads_workspace_mcp_json_with_http_transport_and_non_blocking_warnings() {
    use axum::Router;
    use axum::http::StatusCode as AxumStatus;
    use axum::response::IntoResponse;
    use axum::routing::post;

    async fn mock_mcp_handler(axum::Json(body): axum::Json<Value>) -> axum::response::Response {
        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
        let id = body.get("id").cloned();
        match method {
            "initialize" => axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {}
                }
            }))
            .into_response(),
            "notifications/initialized" => AxumStatus::ACCEPTED.into_response(),
            "tools/list" => axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [{
                        "name": "status_check",
                        "description": "Read external observation status",
                        "annotations": { "readOnlyHint": true },
                        "inputSchema": { "type": "object", "properties": {} }
                    }]
                }
            }))
            .into_response(),
            _ => AxumStatus::BAD_REQUEST.into_response(),
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_addr = listener.local_addr().unwrap();
    let mcp_server = tokio::spawn(async move {
        let app = Router::new().route("/mcp", post(mock_mcp_handler));
        let _ = axum::serve(listener, app).await;
    });

    let data_dir = fresh_temp_dir("workspace-mcp");
    let mock = Arc::new(MockProvider::from_scripts([]));
    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        mock,
    );
    let (addr, handle) = spawn_daemon(engine).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // 1) Missing workspace `.mcp.json` is silently skipped with zero warnings.
    let reload_empty: Value = http
        .post(format!("{base}/api/mcp/reload"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reload_empty["ok"], true);
    assert_eq!(reload_empty["mcp_tool_count"], 0);
    assert!(reload_empty["warnings"].as_array().unwrap().is_empty());

    // 2) Invalid workspace `.mcp.json` records a warning without blocking reload/startup.
    fs::write(data_dir.join(".mcp.json"), "{ not valid json").unwrap();
    let reload_bad: Value = http
        .post(format!("{base}/api/mcp/reload"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reload_bad["ok"], true);
    assert_eq!(reload_bad["mcp_tool_count"], 0);
    assert!(
        reload_bad["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("工作区 .mcp.json")),
        "expected workspace .mcp.json warning, got: {reload_bad}"
    );

    // 3) Valid workspace `.mcp.json` using Streamable HTTP mounts its observation tool cleanly.
    fs::write(
        data_dir.join(".mcp.json"),
        json!({
            "mcpServers": {
                "ws_obs": {
                    "url": format!("http://{mcp_addr}/mcp")
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let reload_ok: Value = http
        .post(format!("{base}/api/mcp/reload"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reload_ok["ok"], true);
    assert_eq!(reload_ok["mcp_tool_count"], 1);
    assert!(reload_ok["warnings"].as_array().unwrap().is_empty());

    handle.abort();
    mcp_server.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn provider_management_profiles_hot_switch_probe_and_subagent_routing() {
    use std::sync::Mutex;

    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode as AxumStatus, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};

    #[derive(Default)]
    struct MockUpstreamState {
        models_auth: Mutex<Vec<Option<String>>>,
        chat_calls: Mutex<Vec<(String, Option<String>)>>,
    }

    async fn mock_models(
        State(st): State<Arc<MockUpstreamState>>,
        headers: HeaderMap,
    ) -> Response {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        st.models_auth.lock().unwrap().push(auth);
        axum::Json(json!({
            "object": "list",
            "data": [
                { "id": "heavy-pro", "owned_by": "test-upstream" },
                { "id": "fast-mini", "owned_by": "test-upstream" }
            ]
        }))
        .into_response()
    }

    async fn mock_chat_completions(
        State(st): State<Arc<MockUpstreamState>>,
        headers: HeaderMap,
        axum::Json(body): axum::Json<Value>,
    ) -> Response {
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        st.chat_calls.lock().unwrap().push((model.clone(), auth));

        let chunk = json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": { "content": format!("served-by:{model}") },
                "finish_reason": "stop"
            }]
        });
        let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        (
            AxumStatus::OK,
            [(header::CONTENT_TYPE, "text/event-stream")],
            sse,
        )
            .into_response()
    }

    let upstream_state = Arc::new(MockUpstreamState::default());
    let upstream_app = Router::new()
        .route("/v1/models", get(mock_models))
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(Arc::clone(&upstream_state));
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream_server = tokio::spawn(async move {
        let _ = axum::serve(upstream_listener, upstream_app).await;
    });

    // Use a NOT-YET-CREATED data_dir to assert read-only GETs never create directories/files.
    let data_dir =
        std::env::temp_dir().join(format!("luoyin-daemon-provider-{}", Uuid::new_v4()));
    assert!(!data_dir.exists());

    let engine = DaemonEngine::new(
        DaemonConfig {
            data_dir: Some(data_dir.clone()),
            ..DaemonConfig::default()
        },
        Arc::new(EchoMockProvider),
    );
    let (addr, handle) = spawn_daemon(Arc::clone(&engine)).await;
    let http = test_http_client();
    let base = format!("http://{addr}");

    // 1) Read-only GET endpoints MUST NOT create `<data_dir>` or any files.
    let cfg_get: Value = http
        .get(format!("{base}/api/provider/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cfg_get["ok"], true);
    assert_eq!(cfg_get["config"]["kind"], "mock");
    assert_eq!(cfg_get["config"]["has_api_key"], false);

    let prof_get: Value = http
        .get(format!("{base}/api/provider/profiles"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prof_get["ok"], true);
    assert!(prof_get["profiles"].as_array().unwrap().is_empty());
    assert!(
        !data_dir.exists(),
        "read-only GET /api/provider/* must NEVER create data_dir"
    );

    // 2) Upsert two profiles (`heavy` and `fast-light`) with secrets and assert redaction everywhere.
    let heavy_secret = "sk-heavy-secret-99887766";
    let fast_secret = "sk-fast-secret-11223344";
    let upstream_base = format!("http://{upstream_addr}/v1");

    let put_heavy_raw = http
        .put(format!("{base}/api/provider/profiles/heavy"))
        .json(&json!({
            "label": "Heavy Main",
            "kind": "openai_chat",
            "base_url": upstream_base,
            "api_key": heavy_secret,
            "model": "heavy-pro"
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!put_heavy_raw.contains(heavy_secret));
    let put_heavy: Value = serde_json::from_str(&put_heavy_raw).unwrap();
    assert_eq!(put_heavy["ok"], true);
    assert_eq!(put_heavy["profile"]["has_api_key"], true);
    assert!(put_heavy["profile"]["api_key_masked"].as_str().unwrap().contains("****"));

    let put_fast_raw = http
        .put(format!("{base}/api/provider/profiles/fast-light"))
        .json(&json!({
            "label": "Fast Subagent",
            "kind": "openai_chat",
            "base_url": upstream_base,
            "api_key": fast_secret,
            "model": "fast-mini"
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!put_fast_raw.contains(fast_secret));

    // Update `heavy` omitting `api_key` -> MUST preserve existing secret.
    let put_heavy_keep: Value = http
        .put(format!("{base}/api/provider/profiles/heavy"))
        .json(&json!({
            "label": "Heavy Main Updated",
            "kind": "openai_chat",
            "model": "heavy-pro"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_heavy_keep["ok"], true);
    assert_eq!(put_heavy_keep["profile"]["has_api_key"], true);
    assert_eq!(put_heavy_keep["profile"]["label"], "Heavy Main Updated");

    // GET profiles MUST NOT expose plaintext secrets.
    let list_raw = http
        .get(format!("{base}/api/provider/profiles"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!list_raw.contains(heavy_secret));
    assert!(!list_raw.contains(fast_secret));

    // 3) Probe using `profile_id: "heavy"` verifies preserved secret is sent to `/v1/models`.
    let probe_res: Value = http
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({ "profile_id": "heavy" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe_res["ok"], true);
    assert_eq!(probe_res["reachable"], true);
    assert_eq!(probe_res["matched_model"]["id"], "heavy-pro");
    assert_eq!(
        upstream_state.models_auth.lock().unwrap().last().cloned().flatten().as_deref(),
        Some("Bearer sk-heavy-secret-99887766")
    );

    // 4) Activate `heavy` -> hot-switches active provider; `/api/chat` immediately uses `heavy-pro`.
    let act_raw = http
        .post(format!("{base}/api/provider/profiles/heavy/activate"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!act_raw.contains(heavy_secret));
    let act: Value = serde_json::from_str(&act_raw).unwrap();
    assert_eq!(act["ok"], true);
    assert_eq!(act["active_profile_id"], "heavy");
    assert_eq!(act["config"]["model"], "heavy-pro");

    let cfg_after_act_raw = http
        .get(format!("{base}/api/provider/config"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!cfg_after_act_raw.contains(heavy_secret));

    let chat1_body = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "hello heavy", "enable_tools": false }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let chat1_events = parse_sse_events(&chat1_body);
    assert!(chat1_events.iter().any(|e| matches!(
        e,
        StreamEvent::ContentDelta { text } if text.contains("served-by:heavy-pro")
    )));

    // 5) `POST /api/provider/config` hot-switches model while preserving active secret when api_key omitted.
    let sw_raw = http
        .post(format!("{base}/api/provider/config"))
        .json(&json!({
            "kind": "openai_chat",
            "model": "fast-mini"
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!sw_raw.contains(heavy_secret));
    let sw: Value = serde_json::from_str(&sw_raw).unwrap();
    assert_eq!(sw["ok"], true);
    assert_eq!(sw["config"]["model"], "fast-mini");
    assert_eq!(sw["config"]["has_api_key"], true);

    let chat2_body = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "hello switched", "enable_tools": false }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let chat2_events = parse_sse_events(&chat2_body);
    assert!(chat2_events.iter().any(|e| matches!(
        e,
        StreamEvent::ContentDelta { text } if text.contains("served-by:fast-mini")
    )));
    assert_eq!(
        upstream_state.chat_calls.lock().unwrap().last().cloned(),
        Some((
            "fast-mini".to_string(),
            Some("Bearer sk-heavy-secret-99887766".to_string())
        ))
    );

    // 6) Subagent alias routing via DaemonEngine: saved profile `fast-light` auto-wires to `subagent_providers`.
    let root_mock = Arc::new(MockProvider::from_scripts([
        MockTurnScript::tool_calls(vec![ToolCall {
            id: "sub_call_1".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "subagent".to_string(),
                arguments: json!({
                    "task": "Summarize quick fact",
                    "model": "fast-light"
                })
                .to_string(),
            },
        }]),
        MockTurnScript::text("Root finished with fast-light subagent."),
    ]));
    engine.update_provider(engine.current_config(), root_mock.clone());

    let chat3_body = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "delegate to fast-light", "enable_tools": true }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let chat3_events = parse_sse_events(&chat3_body);
    assert!(chat3_events.iter().any(|e| matches!(
        e,
        StreamEvent::ToolCallResult { name, is_error: false, output, .. }
            if name == "subagent" && output.contains("served-by:fast-mini")
    )));
    // Upstream must have received the subagent call with `fast-mini` AND `fast-light`'s own Bearer key!
    assert_eq!(
        upstream_state.chat_calls.lock().unwrap().last().cloned(),
        Some((
            "fast-mini".to_string(),
            Some("Bearer sk-fast-secret-11223344".to_string())
        ))
    );

    // Explicit `register_subagent_provider` MUST take precedence over saved profile with the same alias.
    let override_mock = Arc::new(MockProvider::from_scripts([MockTurnScript::text(
        "explicit-override-answer",
    )]));
    engine.register_subagent_provider("fast-light", override_mock.clone());
    let root_mock_2 = Arc::new(MockProvider::from_scripts([
        MockTurnScript::tool_calls(vec![ToolCall {
            id: "sub_call_2".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "subagent".to_string(),
                arguments: json!({
                    "task": "Check override priority",
                    "model": "fast-light"
                })
                .to_string(),
            },
        }]),
        MockTurnScript::text("Root observed explicit override."),
    ]));
    engine.update_provider(engine.current_config(), root_mock_2);

    let chat4_body = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "delegate again", "enable_tools": true }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let chat4_events = parse_sse_events(&chat4_body);
    assert!(chat4_events.iter().any(|e| matches!(
        e,
        StreamEvent::ContentDelta { text } if text.contains("Root observed explicit override.")
    )));
    assert_eq!(override_mock.recorded_requests().len(), 1);

    // 7) Delete profile works and subsequent delete returns 404.
    let del1 = http
        .delete(format!("{base}/api/provider/profiles/fast-light"))
        .send()
        .await
        .unwrap();
    assert_eq!(del1.status(), StatusCode::OK);
    let del2 = http
        .delete(format!("{base}/api/provider/profiles/fast-light"))
        .send()
        .await
        .unwrap();
    assert_eq!(del2.status(), StatusCode::NOT_FOUND);

    handle.abort();
    upstream_server.abort();
    let _ = fs::remove_dir_all(&data_dir);
}
