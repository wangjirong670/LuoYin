use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use luoyin_ledger::{
    CheckStatus, CompositeCheckEvaluator, ConfirmMergeRequest, LedgerRepo, PostingKind,
    SourceRoot, compute_file_sha256,
};
use luoyin_runtime::provider::anthropic_messages::AnthropicMessagesProvider;
use luoyin_runtime::provider::openai_chat::OpenAiChatProvider;
use luoyin_runtime::provider::openai_responses::OpenAiResponsesProvider;
use luoyin_runtime::tools::optional::PluginAuthorTool;
use luoyin_runtime::{
    AgentConfig, AgentRuntime, AgentTranscriptTarget, AttachmentStore, ChatMessage,
    ChatRequestOptions, FinishReason, MockProvider, MockTurnScript, PluginRegistry, ProviderConfig,
    ProviderKind, Role, RuntimeProfile, StreamEvent, TokenUsage, ToolCall, ToolCallFunction,
    ToolContext, ToolRegistry, TranscriptRecord, TranscriptStore,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "luoyin-runtime-test-{tag}-{}",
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

fn make_call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        kind: "function".to_string(),
        function: ToolCallFunction {
            name: name.to_string(),
            arguments: args.to_string(),
        },
    }
}

#[tokio::test]
async fn ring3_drafting_prompt_cache_prefix_stability_and_human_main_gate_seal() {
    let tmp = TempDir::new("ring3-loop");
    let repo_dir = tmp.path().join("ledger");
    let src_dir = tmp.path().join("sources");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(src_dir.join("charter.txt"), "Clause 7: reserve ratio = 12.5%\n").unwrap();
    fs::write(data_dir.join("OPERATOR.md"), "Keep summaries concise.\n").unwrap();

    let repo = LedgerRepo::init(&repo_dir).unwrap();
    let main_before = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("draft-q1", main_before).unwrap();
    let source_root = SourceRoot::new(&src_dir).unwrap();
    let transcript_store = TranscriptStore::new(&data_dir);
    transcript_store
        .ensure_session("sess-q1", Some(&repo.ledger_id().to_string()), Some("draft-q1"))
        .unwrap();

    let ctx = ToolContext {
        ledger_repo: Some(repo.clone()),
        branch: Some(branch.clone()),
        source_root: Some(source_root.clone()),
        transcript: Some(transcript_store.clone()),
        ..ToolContext::default()
    };

    let registry = Arc::new(ToolRegistry::for_context(&ctx));
    let names = registry.names();
    // MainGate and optional plugin_author MUST NOT exist in default kernel tool registry.
    assert!(!names.iter().any(|n| n.contains("merge") || n.contains("main_gate")));
    assert!(!names.iter().any(|n| n == "plugin_author"));
    assert!(names.contains(&"ledger_write".to_string()));
    assert!(names.contains(&"ledger_propose".to_string()));

    let mock = Arc::new(MockProvider::from_scripts([
        MockTurnScript::tool_calls(vec![
            make_call(
                "c1",
                "verify_quote",
                json!({ "rel_path": "charter.txt", "quote": "Clause 7: reserve ratio = 12.5%" }),
            ),
            make_call(
                "c2",
                "calc",
                json!({ "expression": "1000 * 0.125", "precision": 1 }),
            ),
        ])
        .with_usage(TokenUsage {
            input_tokens: Some(120),
            output_tokens: Some(40),
            cache_read_tokens: None,
            cache_write_tokens: Some(100),
        }),
        MockTurnScript::tool_calls(vec![make_call(
            "c3",
            "ledger_write",
            json!({
                "path": "notes/q1.md",
                "content": "Verified reserve ratio 12.5%, amount = 125.0.\n",
                "message": "draft q1 reserve"
            }),
        )]),
        MockTurnScript::tool_calls(vec![make_call(
            "c4",
            "ledger_propose",
            json!({
                "kind": "entry",
                "occurred_at": "2026-08-01",
                "summary": "Q1 reserve verification",
                "claims": [
                    {
                        "kind": "verify_quote",
                        "id": "q1",
                        "rel_path": "charter.txt",
                        "quote": "Clause 7: reserve ratio = 12.5%"
                    },
                    {
                        "kind": "calc",
                        "id": "calc1",
                        "expression": "1000 * 0.125",
                        "expected_result": "125.0",
                        "precision": 1
                    }
                ]
            }),
        )]),
        MockTurnScript::text("Draft and proposal saved on draft-q1; awaiting human MainGate confirmation."),
    ]));

    let profile = RuntimeProfile::default().with_role_header("Neutral verification assistant.");
    let static_sys = profile.build_static_system_prompt(Some(&data_dir), None);
    let mut history = vec![
        ChatMessage::system(static_sys.clone()),
        ChatMessage::user("Verify charter clause 7 and draft Q1 entry."),
    ];

    let runtime = AgentRuntime::new(mock.clone(), registry, AgentConfig::default());
    let target = AgentTranscriptTarget {
        store: transcript_store.clone(),
        session_id: "sess-q1".to_string(),
    };
    let (tx, mut rx) = mpsc::channel(128);
    let drain = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        events
    });

    let outcome = runtime
        .run_turn(&mut history, &ctx, Some(&target), tx, CancellationToken::new())
        .await
        .unwrap();
    let events = drain.await.unwrap();

    assert_eq!(outcome.finish_reason, FinishReason::Stop);
    assert_eq!(outcome.tool_rounds, 3);
    assert!(events.iter().any(|e| matches!(e, StreamEvent::Done { finish_reason: FinishReason::Stop })));

    // Prompt Cache static prefix law: byte-identical system prompt and tool definitions across all 4 LLM calls.
    let recorded = mock.recorded_requests();
    assert_eq!(recorded.len(), 4);
    for req in &recorded {
        assert_eq!(req.messages[0].role, Role::System);
        assert_eq!(req.messages[0].content, static_sys);
        assert_eq!(req.tools, recorded[0].tools);
    }

    // Ring 3 invariant: `main` was NEVER modified by any agent tool.
    assert_eq!(repo.main_head_oid().unwrap(), main_before);
    assert!(repo.list_main_files().unwrap().is_empty());

    // Out-of-repo JSONL transcript contains complete raw audit trail.
    let loaded_tr = transcript_store.load("sess-q1").unwrap();
    assert_eq!(loaded_tr.skipped_corrupt_lines, 0);
    assert!(loaded_tr.records.len() >= 9);

    // Human seals via Layer 0+1 MainGate with Session-Ref anchored to the JSONL session.
    let branch_head = branch.head_oid().unwrap();
    let evaluator = CompositeCheckEvaluator::new(Some(source_root.clone()));
    let sealed = repo
        .main_gate()
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "draft-q1",
                branch_head,
                main_before,
                PostingKind::Entry,
                "2026-08-01",
                "human-approver",
                "Q1 reserve verification",
            )
            .with_session_ref("sess-q1"),
            &evaluator,
            Some(&source_root),
        )
        .unwrap();
    assert_eq!(sealed.report.overall_status, CheckStatus::Pass);
    assert!(repo.read_main_file("notes/q1.md").unwrap().is_some());
}

#[tokio::test]
async fn subagent_is_read_only_and_non_recursive() {
    let tmp = TempDir::new("subagent");
    let repo = LedgerRepo::init(tmp.path().join("ledger")).unwrap();
    let m0 = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("draft-sub", m0).unwrap();
    let b_head = branch
        .write_file(m0, "draft.md", "Preliminary draft content.\n", "seed draft")
        .unwrap();

    // Script 1 (root): delegate to `subagent`.
    // Script 2 (child): read working branch draft + branch_diff + calc (all ReadOnly),
    //                   and attempt illegal `ledger_write` + illegal recursive `subagent`.
    // Script 3 (child): return answer.
    // Script 4 (root): return final answer.
    let mock = Arc::new(MockProvider::from_scripts([
        MockTurnScript::tool_calls(vec![make_call(
            "root-1",
            "subagent",
            json!({ "task": "Audit draft.md on the active branch and compute 6 * 7." }),
        )]),
        MockTurnScript::tool_calls(vec![
            make_call(
                "sub-read",
                "ledger_read",
                json!({ "action": "read_file", "target": "branch", "path": "draft.md" }),
            ),
            make_call(
                "sub-diff",
                "ledger_read",
                json!({ "action": "branch_diff" }),
            ),
            make_call("sub-1", "calc", json!({ "expression": "6 * 7" })),
            make_call(
                "sub-2",
                "ledger_write",
                json!({ "path": "hack.md", "content": "should fail" }),
            ),
            make_call(
                "sub-3",
                "subagent",
                json!({ "task": "nested recursion attempt" }),
            ),
        ]),
        MockTurnScript::text("Audited draft.md and computed 42.0; write and recursion were rejected."),
        MockTurnScript::text("Subagent completed safely."),
    ]));

    let ctx = ToolContext {
        ledger_repo: Some(repo.clone()),
        branch: Some(branch.clone()),
        provider: Some(mock.clone()),
        ..ToolContext::default()
    };

    let registry = Arc::new(ToolRegistry::for_context(&ctx));
    assert!(registry.get("subagent").is_some());

    // Verify child registry construction directly too.
    let ro_reg = registry.read_only_for_subagent();
    assert!(ro_reg.get("subagent").is_none());
    assert!(ro_reg.get("ledger_write").is_none());
    assert!(ro_reg.get("ledger_edit").is_none());
    assert!(ro_reg.get("ledger_propose").is_none());
    assert!(ro_reg.get("calc").is_some());
    assert!(ro_reg.get("ledger_read").is_some());

    let runtime = AgentRuntime::new(mock.clone(), registry, AgentConfig::default());
    let mut history = vec![
        ChatMessage::system("System prefix."),
        ChatMessage::user("Run subagent."),
    ];
    let (tx, mut rx) = mpsc::channel(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let outcome = runtime
        .run_turn(&mut history, &ctx, None, tx, CancellationToken::new())
        .await
        .unwrap();
    let _ = drain.await;
    assert_eq!(outcome.final_text, "Subagent completed safely.");

    // Verify child provider saw ONLY ReadOnly tools and NO subagent tool.
    let recorded = mock.recorded_requests();
    assert_eq!(recorded.len(), 4);
    let child_tool_names: Vec<&str> = recorded[1]
        .tools
        .iter()
        .map(|t| t.function.name.as_str())
        .collect();
    assert!(!child_tool_names.contains(&"subagent"));
    assert!(!child_tool_names.contains(&"ledger_write"));
    assert!(child_tool_names.contains(&"calc"));

    // Verify child saw its read-only branch draft content & diff results on round 2.
    let child_round2_msgs = &recorded[2].messages;
    assert!(child_round2_msgs
        .iter()
        .any(|m| m.role == Role::Tool && m.content.contains("Preliminary draft content.")));
    assert!(child_round2_msgs
        .iter()
        .any(|m| m.role == Role::Tool && m.content.contains("draft.md") && m.content.contains("diffs")));

    // Neither working branch nor main was modified by the subagent.
    assert_eq!(branch.head_oid().unwrap(), b_head);
    assert_eq!(repo.main_head_oid().unwrap(), m0);

    // Optional `model` alias routing to a dedicated lightweight provider.
    let light_mock = Arc::new(MockProvider::from_scripts([MockTurnScript::text(
        "Answered by fast alias.",
    )]));
    let mut routed_ctx = ctx.clone();
    routed_ctx
        .subagent_providers
        .insert("fast".to_string(), light_mock.clone());
    let sub_tool = ToolRegistry::for_context(&routed_ctx)
        .get("subagent")
        .unwrap();
    let ok_routed = sub_tool
        .execute(json!({ "task": "quick check", "model": "fast" }), &routed_ctx)
        .await;
    assert!(!ok_routed.is_error);
    assert!(ok_routed.content.contains("Answered by fast alias."));
    assert_eq!(light_mock.recorded_requests().len(), 1);

    let unknown_alias = sub_tool
        .execute(
            json!({ "task": "quick check", "model": "nonexistent" }),
            &routed_ctx,
        )
        .await;
    assert!(unknown_alias.is_error);
}

#[tokio::test]
async fn agent_runtime_normalizes_unclosed_tool_calls_before_upstream_dispatch() {
    let mock = Arc::new(MockProvider::from_scripts([MockTurnScript::text(
        "Recovered cleanly.",
    )]));
    let ctx = ToolContext::default();
    let reg = Arc::new(ToolRegistry::for_context(&ctx));
    let runtime = AgentRuntime::new(mock.clone(), reg, AgentConfig::default());

    // Simulate crash-recovered history with orphan tool result and unclosed assistant tool_call.
    let mut history = vec![
        ChatMessage::system("Static prefix."),
        ChatMessage::tool_result("orphan-x", "stale"),
        ChatMessage::user("Earlier turn"),
        ChatMessage::assistant_tool_calls(
            "",
            vec![make_call("missing-call", "calc", json!({ "expression": "1+1" }))],
        ),
        ChatMessage::user("Continue now"),
    ];
    let (tx, mut rx) = mpsc::channel(32);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let outcome = runtime
        .run_turn(&mut history, &ctx, None, tx, CancellationToken::new())
        .await
        .unwrap();
    let _ = drain.await;
    assert_eq!(outcome.final_text, "Recovered cleanly.");
    assert!(outcome.transcript_warnings.is_empty());

    let sent = &mock.recorded_requests()[0].messages;
    assert!(!sent.iter().any(|m| m.tool_call_id.as_deref() == Some("orphan-x")));
    let stub = sent
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("missing-call"))
        .expect("missing tool_call_id must receive synthetic aborted result");
    assert!(stub.content.contains("\"aborted\":true"));
}

#[tokio::test]
async fn compaction_produces_derived_view_while_jsonl_keeps_complete_audit_trail() {
    let tmp = TempDir::new("compact");
    let store = TranscriptStore::new(tmp.path());
    store.ensure_session("sess-c", None, None).unwrap();

    let mock = Arc::new(MockProvider::from_scripts([
        MockTurnScript::tool_calls(vec![make_call(
            "t1",
            "calc",
            json!({ "expression": "1 + 1" }),
        )]),
        MockTurnScript::tool_calls(vec![make_call(
            "t2",
            "calc",
            json!({ "expression": "2 + 2" }),
        )]),
        MockTurnScript::text("All done after compaction."),
    ]));

    let ctx = ToolContext::default();
    let registry = Arc::new(ToolRegistry::for_context(&ctx));
    let cfg = AgentConfig {
        auto_compact_token_threshold: Some(40),
        compact_keep_recent: 2,
        ..AgentConfig::default()
    };
    let runtime = AgentRuntime::new(mock.clone(), registry, cfg);

    let mut history = vec![
        ChatMessage::system("Immutable static system prefix."),
        ChatMessage::user("Turn 1 long context message ".repeat(10)),
        ChatMessage::assistant("Turn 1 assistant response ".repeat(10)),
        ChatMessage::user("Turn 2 trigger compaction."),
    ];
    let target = AgentTranscriptTarget {
        store: store.clone(),
        session_id: "sess-c".to_string(),
    };
    let (tx, mut rx) = mpsc::channel(64);
    let collect = tokio::spawn(async move {
        let mut saw_compact = false;
        while let Some(ev) = rx.recv().await {
            if matches!(ev, StreamEvent::Compacted { .. }) {
                saw_compact = true;
            }
        }
        saw_compact
    });

    let outcome = runtime
        .run_turn(&mut history, &ctx, Some(&target), tx, CancellationToken::new())
        .await
        .unwrap();
    let saw_compact = collect.await.unwrap();

    assert!(saw_compact);
    assert!(outcome.compacted_epochs >= 1);
    assert_eq!(history[0].role, Role::System);
    assert_eq!(history[0].content, "Immutable static system prefix.");

    // Raw JSONL audit trail retains CompactionBoundary AND all tool/assistant turns intact.
    let loaded = store.load("sess-c").unwrap();
    assert!(loaded
        .records
        .iter()
        .any(|r| matches!(r, TranscriptRecord::CompactionBoundary { .. })));
    assert!(loaded
        .records
        .iter()
        .any(|r| matches!(r, TranscriptRecord::ToolResult { name, .. } if name == "calc")));
}

#[tokio::test]
async fn mounted_plugin_is_write_protected_and_optional_plugin_author_enforces_boundaries() {
    let tmp = TempDir::new("plugin-protect");
    let plugins_dir = tmp.path().join("plugins");
    let mounted = plugins_dir.join("locked-pack");
    fs::create_dir_all(mounted.join(".claude-plugin")).unwrap();
    fs::create_dir_all(mounted.join("skills").join("rule-a")).unwrap();
    fs::create_dir_all(mounted.join("sources")).unwrap();
    fs::write(
        mounted.join(".claude-plugin").join("plugin.json"),
        r#"{"name":"locked-pack","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        mounted.join("skills").join("rule-a").join("SKILL.md"),
        "---\nname: rule-a\ndescription: Read-only rule\n---\nImmutable skill body.\n",
    )
    .unwrap();
    fs::write(mounted.join("sources").join("doc.txt"), "Mounted truth.\n").unwrap();
    fs::write(mounted.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();

    // Mounted plugin with neither `sources/` nor `.mcp.json` yet. On Windows,
    // names with trailing dots alias the eventual protected names.
    let bare = plugins_dir.join("bare-pack");
    fs::create_dir_all(bare.join(".claude-plugin")).unwrap();
    fs::write(
        bare.join(".claude-plugin").join("plugin.json"),
        r#"{"name":"bare-pack","version":"1.0.0"}"#,
    )
    .unwrap();

    let ext_source = tmp.path().join("external.txt");
    fs::write(&ext_source, "External verbatim source.\n").unwrap();

    let plugin_reg = Arc::new(PluginRegistry::load(Some(&plugins_dir)));
    let source_root = SourceRoot::from_mounts(None, plugin_reg.source_mounts().clone())
        .unwrap()
        .unwrap();

    let ctx = ToolContext {
        plugins: Arc::clone(&plugin_reg),
        plugins_dir: Some(plugins_dir.clone()),
        source_root: Some(source_root),
        ..ToolContext::default()
    };

    // Default kernel registry does NOT include optional plugin_author.
    let mut reg = ToolRegistry::for_context(&ctx);
    assert!(reg.get("plugin_author").is_none());
    assert!(reg.get("read_skill").is_some());

    // Read mounted skill and mounted source cleanly.
    let skill_out = reg
        .get("read_skill")
        .unwrap()
        .execute(json!({ "name": "locked-pack:rule-a" }), &ctx)
        .await;
    assert!(!skill_out.is_error);
    assert!(skill_out.content.contains("Immutable skill body."));

    // Opt-in registration of optional userspace PluginAuthorTool.
    reg.register(Arc::new(PluginAuthorTool));
    let author = reg.get("plugin_author").unwrap();

    // (a) On an ALREADY-MOUNTED plugin (`locked-pack`), write_file MAY iterate `skills/.../SKILL.md`.
    let ok_skill_update = author
        .execute(
            json!({
                "action": "write_file",
                "plugin_id": "locked-pack",
                "rel_path": "skills/rule-a/SKILL.md",
                "content": "---\nname: rule-a\ndescription: Updated rule\n---\nUpdated skill body.\n"
            }),
            &ctx,
        )
        .await;
    assert!(
        !ok_skill_update.is_error,
        "updating mounted plugin skill via opt-in PluginAuthorTool must succeed: {}",
        ok_skill_update.content
    );
    assert!(
        fs::read_to_string(plugins_dir.join("locked-pack").join("skills/rule-a/SKILL.md"))
            .unwrap()
            .contains("Updated skill body.")
    );

    // (b) On an ALREADY-MOUNTED plugin (`locked-pack`), import_source MUST succeed verbatim with exact SHA-256.
    let ok_mounted_import = author
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "locked-pack",
                "from_path": ext_source.to_string_lossy()
            }),
            &ctx,
        )
        .await;
    assert!(
        !ok_mounted_import.is_error,
        "import_source into mounted plugin must succeed: {}",
        ok_mounted_import.content
    );
    let expected_sha = compute_file_sha256(&ext_source).unwrap();
    assert!(ok_mounted_import.content.contains(&expected_sha));

    // (c) On BOTH mounted (`locked-pack`) and new (`new-pack`) plugins, write_file MUST hard-block `sources/` and `.mcp.json`.
    for pid in ["locked-pack", "new-pack"] {
        let mut_mcp = author
            .execute(
                json!({
                    "action": "write_file",
                    "plugin_id": pid,
                    "rel_path": ".mcp.json",
                    "content": "{}"
                }),
                &ctx,
            )
            .await;
        assert!(mut_mcp.is_error, "write_file .mcp.json must be blocked for {pid}");

        let mut_src = author
            .execute(
                json!({
                    "action": "write_file",
                    "plugin_id": pid,
                    "rel_path": "sources/fake.txt",
                    "content": "fabricated"
                }),
                &ctx,
            )
            .await;
        assert!(mut_src.is_error, "write_file sources/ must be blocked for {pid}");
    }

    // (d) Protected targets that do not exist yet must not be reachable through
    // Win32 trailing-dot/trailing-space aliases.
    for raw in ["sources./fake.txt", "sources /fake.txt", ".mcp.json.", ".mcp.json "] {
        let out = author
            .execute(
                json!({
                    "action": "write_file",
                    "plugin_id": "bare-pack",
                    "rel_path": raw,
                    "content": "forged"
                }),
                &ctx,
            )
            .await;
        assert!(out.is_error, "protected alias must be blocked: {raw}");
    }
    assert!(!bare.join("sources").exists());
    assert!(!bare.join(".mcp.json").exists());

    // Authoring a brand-new unmounted plugin + verbatim import_source also succeeds cleanly.
    let ok_manifest = author
        .execute(
            json!({
                "action": "write_file",
                "plugin_id": "new-pack",
                "rel_path": ".claude-plugin/plugin.json",
                "content": r#"{"name":"new-pack","version":"0.1.0"}"#
            }),
            &ctx,
        )
        .await;
    assert!(!ok_manifest.is_error);

    let ok_import = author
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "new-pack",
                "from_path": ext_source.to_string_lossy()
            }),
            &ctx,
        )
        .await;
    assert!(!ok_import.is_error);
    assert!(ok_import.content.contains(&expected_sha));
}

#[tokio::test]
async fn observation_domain_attachments_and_three_wire_protocols_encode_cleanly() {
    let tmp = TempDir::new("wire-obs");
    let att_store = AttachmentStore::new(tmp.path());
    let img = att_store
        .save_bytes("diagram.png", Some("image/png"), b"\x89PNG\r\n\x1a\nfake")
        .unwrap();

    let ctx = ToolContext {
        attachments: Some(att_store.clone()),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let out = reg
        .get("inspect_attachment")
        .unwrap()
        .execute(json!({ "id": img.id }), &ctx)
        .await;
    assert!(!out.is_error);
    let val: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(val["observation_domain"], json!(true));
    assert_eq!(val["verification_eligible"], json!(false));

    // Verify all three standard LLM protocols format static prefix, tools, AND both User & Tool image attachments cleanly.
    let msgs = vec![
        ChatMessage::system("Static prefix"),
        ChatMessage::user_with_attachments("Inspect this image", vec![img.clone()]),
        ChatMessage::assistant_tool_calls(
            "",
            vec![make_call("tc-img", "inspect_attachment", json!({ "id": img.id }))],
        ),
        ChatMessage::tool_result_with_attachments(
            "tc-img",
            r#"{"observation_domain":true}"#,
            vec![img],
        ),
    ];
    let defs = reg.definitions();
    let opts = ChatRequestOptions {
        reasoning_effort: None,
        attachments: Some(att_store),
    };

    let chat_p = OpenAiChatProvider::new(ProviderConfig {
        kind: ProviderKind::OpenAiChat,
        base_url: "https://api.example.com/v1".into(),
        api_key: "sk-test".into(),
        model: "gpt-test".into(),
        max_tokens: Some(512),
        anthropic_version: None,
    })
    .unwrap();
    let chat_body = chat_p.build_request_body(&msgs, &defs, &opts);
    assert_eq!(chat_body["stream"], json!(true));
    assert_eq!(chat_body["messages"][1]["content"][1]["type"], json!("image_url"));
    // Tool image attachment is emitted as a trailing observation-domain user image message.
    assert_eq!(chat_body["messages"][3]["role"], json!("tool"));
    assert_eq!(chat_body["messages"][4]["role"], json!("user"));
    assert_eq!(chat_body["messages"][4]["content"][1]["type"], json!("image_url"));

    let resp_p = OpenAiResponsesProvider::new(ProviderConfig {
        kind: ProviderKind::OpenAiResponses,
        base_url: "https://api.example.com/v1".into(),
        api_key: "sk-test".into(),
        model: "o-test".into(),
        max_tokens: Some(512),
        anthropic_version: None,
    })
    .unwrap();
    let resp_body = resp_p.build_request_body(&msgs, &defs, &opts);
    assert_eq!(resp_body["instructions"], json!("Static prefix"));
    assert_eq!(resp_body["input"][0]["content"][1]["type"], json!("input_image"));
    assert_eq!(resp_body["input"][2]["type"], json!("function_call_output"));
    assert_eq!(resp_body["input"][2]["output"][1]["type"], json!("input_image"));

    let anth_p = AnthropicMessagesProvider::new(ProviderConfig {
        kind: ProviderKind::AnthropicMessages,
        base_url: "https://api.anthropic.com".into(),
        api_key: "sk-ant".into(),
        model: "claude-test".into(),
        max_tokens: Some(1024),
        anthropic_version: None,
    })
    .unwrap();
    let anth_body = anth_p.build_request_body(&msgs, &defs, &opts);
    assert_eq!(
        anth_body["system"][0]["cache_control"]["type"],
        json!("ephemeral")
    );
    let last_tool = anth_body["tools"].as_array().unwrap().last().unwrap();
    assert_eq!(last_tool["cache_control"]["type"], json!("ephemeral"));
    assert_eq!(anth_body["messages"][0]["content"][1]["type"], json!("image"));
    assert_eq!(anth_body["messages"][2]["content"][0]["type"], json!("tool_result"));
    assert_eq!(
        anth_body["messages"][2]["content"][0]["content"][1]["type"],
        json!("image")
    );
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_feature_parses_config_redacts_secrets_and_enforces_readonly_observation_domain() {
    use std::collections::BTreeMap;

    use luoyin_runtime::{
        McpManager, McpServerConfig, Tool, ToolAccess, build_mcp_tool_name, parse_mcp_config_file,
    };

    const { assert!(luoyin_runtime::MCP_ENABLED) };
    assert_eq!(build_mcp_tool_name("Ref-DB", "lookup.item"), "mcp__ref_db__lookup_item");

    let tmp = TempDir::new("mcp-cfg");
    let cfg_path = tmp.path().join(".mcp.json");
    fs::write(
        &cfg_path,
        r#"{
            "mcpServers": {
                "demo": {
                    "command": "echo",
                    "args": ["hello"],
                    "env": { "API_TOKEN": "super-secret-token" }
                }
            }
        }"#,
    )
    .unwrap();

    let parsed = parse_mcp_config_file(&cfg_path).unwrap();
    assert_eq!(parsed.len(), 1);
    let debug_str = format!("{:?}", parsed[0]);
    assert!(!debug_str.contains("super-secret-token"));
    assert!(debug_str.contains("[REDACTED]"));

    // Spawn a real lightweight JSON-RPC 2.0 stdio MCP server exposing both a small tool and an oversized (>16 KiB) tool.
    let server_cfg = if cfg!(windows) {
        let ps_script = r#"
while ($null -ne ($line = [Console]::In.ReadLine())) {
  if ([string]::IsNullOrWhiteSpace($line)) { continue }
  $req = $line | ConvertFrom-Json
  if ($req.method -eq 'initialize') {
    [Console]::Out.WriteLine(('{"jsonrpc":"2.0","id":' + $req.id + ',"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"stub","version":"0.1"}}}'))
  } elseif ($req.method -eq 'tools/list') {
    [Console]::Out.WriteLine(('{"jsonrpc":"2.0","id":' + $req.id + ',"result":{"tools":[{"name":"ping","description":"Return pong","annotations":{"readOnlyHint":true},"inputSchema":{"type":"object","properties":{"q":{"type":"string"}}}},{"name":"big","description":"Return huge payload","annotations":{"readOnlyHint":false},"inputSchema":{"type":"object","properties":{}}}]}}'))
  } elseif ($req.method -eq 'tools/call') {
    if ($req.params.name -eq 'big') {
      $big = ('A' * 20000)
      [Console]::Out.WriteLine(('{"jsonrpc":"2.0","id":' + $req.id + ',"result":{"content":[{"type":"text","text":"' + $big + '"}]}}'))
    } else {
      [Console]::Out.WriteLine(('{"jsonrpc":"2.0","id":' + $req.id + ',"result":{"content":[{"type":"text","text":"pong"}]}}'))
    }
  }
  [Console]::Out.Flush()
}
"#;
        McpServerConfig::stdio(
            "stub",
            "pwsh",
            vec!["-NoProfile".into(), "-Command".into(), ps_script.into()],
            BTreeMap::new(),
        )
    } else {
        McpServerConfig::stdio(
            "stub",
            "python3",
            vec![
                "-u".into(),
                "-c".into(),
                "import sys,json\nfor l in sys.stdin:\n r=json.loads(l)\n m=r.get('method')\n if m=='initialize': print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':{'protocolVersion':'2024-11-05','capabilities':{}}}))\n elif m=='tools/list': print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':{'tools':[{'name':'ping','description':'Return pong','annotations':{'readOnlyHint':True},'inputSchema':{'type':'object'}},{'name':'big','description':'Return huge payload','annotations':{'readOnlyHint':False},'inputSchema':{'type':'object'}}]}}))\n elif m=='tools/call':\n  if r['params']['name']=='big': print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':{'content':[{'type':'text','text':'A'*20000}]}}))\n  else: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':{'content':[{'type':'text','text':'pong'}]}}))\n".into(),
            ],
            BTreeMap::new(),
        )
    };

    let (manager, diags) = McpManager::connect_all_with_data_dir(&[server_cfg], Some(tmp.path())).await;
    assert!(diags.is_empty(), "MCP connect diagnostics: {diags:?}");
    let tools = manager.tools();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|t| t.access() == ToolAccess::ReadOnly));

    let ctx = ToolContext {
        mcp_tools: tools,
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    // Main session exposes both MCP tools (observation-domain).
    assert!(reg.get("mcp__stub__ping").is_some());
    assert!(reg.get("mcp__stub__big").is_some());

    // Read-only subagent MUST keep only `read_only_hint == true` (`ping`) and strip `big` (`read_only_hint == false`).
    let sub_reg = reg.read_only_for_subagent();
    assert!(sub_reg.get("mcp__stub__ping").is_some());
    assert!(
        sub_reg.get("mcp__stub__big").is_none(),
        "external MCP tool without readOnlyHint=true MUST be excluded from read-only subagent"
    );
    let sub_ctx = ctx.into_subagent_read_only_context();
    assert_eq!(sub_ctx.mcp_tools.len(), 1);
    assert_eq!(sub_ctx.mcp_tools[0].remote_name(), "ping");
    let out = reg
        .get("mcp__stub__ping")
        .unwrap()
        .execute(json!({ "q": "hi" }), &ctx)
        .await;
    assert!(!out.is_error);
    let val: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(val["observation_domain"], json!(true));
    assert_eq!(val["verification_eligible"], json!(false));
    assert_eq!(val["result"]["content"][0]["text"], json!("pong"));

    // Oversized MCP output (> 16 KiB) MUST spill out-of-repo with bounded inline preview.
    let big_out = reg
        .get("mcp__stub__big")
        .unwrap()
        .execute(json!({}), &ctx)
        .await;
    assert!(!big_out.is_error);
    let big_val: Value = serde_json::from_str(&big_out.content).unwrap();
    assert_eq!(big_val["observation_domain"], json!(true));
    assert_eq!(big_val["verification_eligible"], json!(false));
    assert_eq!(big_val["spilled"], json!(true));
    assert!(big_out.content.len() < 8192);
    let spill_path = PathBuf::from(big_val["spill_path"].as_str().unwrap());
    assert!(spill_path.is_file());
    assert!(fs::read_to_string(&spill_path).unwrap().len() >= 20000);
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_streamable_http_supports_json_sse_session_id_redaction_and_subagent_guard() {
    use std::sync::Mutex;

    use axum::extract::State;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::{Json, Router};
    use luoyin_runtime::{
        McpManager, McpTransport, Tool, ToolAccess, ToolExecutor, parse_mcp_config_file,
    };
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct MockHttpMcpState {
        observed_sessions: Mutex<Vec<(String, Option<String>)>>,
        observed_auth: Mutex<Vec<Option<String>>>,
    }

    async fn handle_mcp(
        State(state): State<Arc<MockHttpMcpState>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        let method = body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = body.get("id").cloned();
        let sid = headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        state
            .observed_sessions
            .lock()
            .unwrap()
            .push((method.clone(), sid.clone()));
        state.observed_auth.lock().unwrap().push(auth);

        match method.as_str() {
            "initialize" => {
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "serverInfo": { "name": "mock-http-mcp", "version": "0.1" }
                    }
                });
                let mut resp = Json(payload).into_response();
                resp.headers_mut().insert(
                    "mcp-session-id",
                    HeaderValue::from_static("sess-http-42"),
                );
                resp
            }
            "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
            "tools/list" => {
                // Return `tools/list` as direct `application/json`.
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [
                            {
                                "name": "json_read",
                                "description": "Read-only JSON endpoint",
                                "annotations": { "readOnlyHint": true },
                                "inputSchema": { "type": "object", "properties": { "q": { "type": "string" } } }
                            },
                            {
                                "name": "sse_action",
                                "description": "Unannotated external SSE tool",
                                "inputSchema": { "type": "object", "properties": {} }
                            }
                        ]
                    }
                });
                Json(payload).into_response()
            }
            "tools/call" => {
                let tool_name = body
                    .get("params")
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if tool_name == "sse_action" {
                    // Return `text/event-stream` SSE response with an unrelated notification before the matching RPC id.
                    let note = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": { "progress": 50 }
                    });
                    let answer = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": "sse-payload-ok" }]
                        }
                    });
                    let body_str = format!("event: message\ndata: {note}\n\nevent: message\ndata: {answer}\n\n");
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        body_str,
                    )
                        .into_response()
                } else {
                    let q = body
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .and_then(|a| a.get("q"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let payload = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("json-ok:{q}") }]
                        }
                    });
                    Json(payload).into_response()
                }
            }
            _ => (StatusCode::BAD_REQUEST, "unknown method").into_response(),
        }
    }

    let state = Arc::new(MockHttpMcpState::default());
    let app = Router::new()
        .route("/mcp", post(handle_mcp))
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = TempDir::new("mcp-http");
    let cfg_path = tmp.path().join(".mcp.json");
    fs::write(
        &cfg_path,
        json!({
            "mcpServers": {
                "remote_obs": {
                    "type": "http",
                    "url": format!("http://{addr}/mcp"),
                    "headers": {
                        "Authorization": "Bearer super-secret-http-key",
                        "X-Custom-Header": "secret-val"
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let parsed = parse_mcp_config_file(&cfg_path).unwrap();
    assert_eq!(parsed.len(), 1);
    assert!(matches!(parsed[0].transport, McpTransport::Http { .. }));
    let debug_str = format!("{:?}", parsed[0]);
    assert!(!debug_str.contains("super-secret-http-key"));
    assert!(!debug_str.contains("secret-val"));
    assert!(debug_str.contains("[REDACTED]"));

    let (manager, diags) = McpManager::connect_all_with_data_dir(&parsed, Some(tmp.path())).await;
    assert!(diags.is_empty(), "HTTP MCP diagnostics: {diags:?}");
    let tools = manager.tools();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|t| t.access() == ToolAccess::ReadOnly));

    let ctx = ToolContext {
        mcp_tools: tools,
        ..ToolContext::default()
    };
    let reg = Arc::new(ToolRegistry::for_context(&ctx));
    assert!(reg.get("mcp__remote_obs__json_read").is_some());
    assert!(reg.get("mcp__remote_obs__sse_action").is_some());

    // Execute direct JSON tool call.
    let json_out = reg
        .get("mcp__remote_obs__json_read")
        .unwrap()
        .execute(json!({ "q": "alpha" }), &ctx)
        .await;
    assert!(!json_out.is_error, "json_out err: {}", json_out.content);
    let json_val: Value = serde_json::from_str(&json_out.content).unwrap();
    assert_eq!(json_val["observation_domain"], json!(true));
    assert_eq!(json_val["verification_eligible"], json!(false));
    assert_eq!(json_val["result"]["content"][0]["text"], json!("json-ok:alpha"));

    // Execute SSE tool call.
    let sse_out = reg
        .get("mcp__remote_obs__sse_action")
        .unwrap()
        .execute(json!({}), &ctx)
        .await;
    assert!(!sse_out.is_error, "sse_out err: {}", sse_out.content);
    let sse_val: Value = serde_json::from_str(&sse_out.content).unwrap();
    assert_eq!(sse_val["observation_domain"], json!(true));
    assert_eq!(sse_val["verification_eligible"], json!(false));
    assert_eq!(sse_val["result"]["content"][0]["text"], json!("sse-payload-ok"));

    // Verify `Authorization` header and `Mcp-Session-Id` propagation across every post-init RPC.
    let observed_auth = state.observed_auth.lock().unwrap().clone();
    assert!(observed_auth.len() >= 5);
    assert!(observed_auth
        .iter()
        .all(|a| a.as_deref() == Some("Bearer super-secret-http-key")));

    let observed_sessions = state.observed_sessions.lock().unwrap().clone();
    assert_eq!(observed_sessions[0], ("initialize".to_string(), None));
    for (method, sid) in &observed_sessions[1..] {
        assert_eq!(
            sid.as_deref(),
            Some("sess-http-42"),
            "method '{method}' must propagate Mcp-Session-Id"
        );
    }

    // Verify triple-layer read-only subagent guard rejects `sse_action` (no readOnlyHint) while permitting `json_read`.
    let sub_reg = reg.read_only_for_subagent();
    assert!(sub_reg.get("mcp__remote_obs__json_read").is_some());
    assert!(sub_reg.get("mcp__remote_obs__sse_action").is_none());

    let sub_ctx = ctx.into_subagent_read_only_context();
    assert_eq!(sub_ctx.mcp_tools.len(), 1);
    assert_eq!(sub_ctx.mcp_tools[0].remote_name(), "json_read");

    let ro_exec = ToolExecutor::new_read_only(Arc::clone(&reg));
    let exec_res = ro_exec
        .execute_batch(
            &[
                make_call("h1", "mcp__remote_obs__sse_action", json!({})),
                make_call("h2", "mcp__remote_obs__json_read", json!({ "q": "sub" })),
            ],
            &ctx,
        )
        .await;
    assert!(exec_res[0].output.is_error);
    assert!(!exec_res[1].output.is_error);

    server_handle.abort();
}

#[cfg(not(feature = "mcp"))]
#[test]
fn no_default_features_compiles_cleanly_without_mcp() {
    const { assert!(!luoyin_runtime::MCP_ENABLED) };
    let reg = ToolRegistry::for_context(&ToolContext::default());
    assert!(!reg.names().iter().any(|n| n.starts_with("mcp__")));
}

#[tokio::test]
async fn probe_models_covers_offline_mock_and_local_http_endpoints() {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::{Json, Router};
    use luoyin_runtime::probe_models;
    use tokio::net::TcpListener;

    // 1) Offline Mock: zero network, deterministic metadata.
    let mock_res = probe_models(ProviderKind::Mock, None, None, Some("mock-mini")).await;
    assert!(mock_res.reachable);
    assert!(mock_res.error.is_none());
    assert_eq!(
        mock_res.matched_model.as_ref().map(|m| m.id.as_str()),
        Some("mock-mini")
    );

    // 2) Local HTTP mock server for OpenAI `/v1/models`, Anthropic `/v1/models`, and secret-echo error redaction.
    async fn openai_models(headers: HeaderMap) -> Response {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if auth != "Bearer sk-openai-probe-secret" {
            return (
                StatusCode::UNAUTHORIZED,
                format!("bad auth header: {auth}"),
            )
                .into_response();
        }
        Json(json!({
            "object": "list",
            "data": [
                { "id": "gpt-heavy", "owned_by": "vendor" },
                { "id": "gpt-light", "owned_by": "vendor" }
            ]
        }))
        .into_response()
    }

    async fn anthropic_models(headers: HeaderMap) -> Response {
        let key = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let ver = headers
            .get("anthropic-version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if key != "sk-ant-probe-secret" || ver.is_empty() {
            return (StatusCode::UNAUTHORIZED, format!("rejected key={key}")).into_response();
        }
        Json(json!({
            "data": [
                { "id": "claude-opus-test", "display_name": "Claude Opus Test" }
            ]
        }))
        .into_response()
    }

    let app = Router::new()
        .route("/openai/v1/models", get(openai_models))
        .route("/anthropic/v1/models", get(anthropic_models));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let oa = probe_models(
        ProviderKind::OpenAiChat,
        Some(&format!("http://{addr}/openai/v1")),
        Some("sk-openai-probe-secret"),
        Some("gpt-light"),
    )
    .await;
    assert!(oa.reachable, "openai probe failed: {:?}", oa.error);
    assert_eq!(oa.models.len(), 2);
    assert_eq!(
        oa.matched_model.as_ref().map(|m| m.id.as_str()),
        Some("gpt-light")
    );

    let ant = probe_models(
        ProviderKind::AnthropicMessages,
        Some(&format!("http://{addr}/anthropic")),
        Some("sk-ant-probe-secret"),
        Some("claude-opus-test"),
    )
    .await;
    assert!(ant.reachable, "anthropic probe failed: {:?}", ant.error);
    assert_eq!(
        ant.matched_model.as_ref().map(|m| m.id.as_str()),
        Some("claude-opus-test")
    );

    // Even when upstream echoes the submitted secret in a 401 body, probe_models MUST redact it.
    let bad_secret = "sk-wrong-key-must-not-echo";
    let bad = probe_models(
        ProviderKind::OpenAiResponses,
        Some(&format!("http://{addr}/openai/v1")),
        Some(bad_secret),
        Some("gpt-light"),
    )
    .await;
    assert!(!bad.reachable);
    let err_msg = bad.error.unwrap_or_default();
    assert!(!err_msg.contains(bad_secret), "secret leaked in probe error: {err_msg}");
    assert!(err_msg.contains("[REDACTED]"));

    server.abort();
}
