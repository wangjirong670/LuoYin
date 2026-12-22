[English](./README.md) | [简体中文](./README.zh-CN.md)

# LuoYin (落印)

> **Once the vermilion seal falls, the record stands.**

LuoYin is a pure-Rust, domain-neutral **deterministic fact ledger and thin cognitive kernel** (`edition = "2024"`, `rust-version = "1.95"`, `unsafe_code = "forbid"`).

It is designed for workflows that combine **high-bandwidth AI drafting**, **deterministic verification against primary sources**, and **accountable human confirmation and auditing**.

LuoYin enforces **separation of mechanism and policy**: the kernel implements reusable, domain-agnostic ledger mechanics, deterministic verification primitives, and a minimal cognitive loop, leaving domain rules and organizational governance to downstream applications and distributions:

- **Domain layers (built downstream)**: legal compliance, financial auditing, scientific research, insurance claims review, engineering and safety incident investigations, and similar high-accountability workflows.
- **Governance profiles (built downstream)**: single-operator local confirmation, team review workflows, or multi-party sign-off and compliance distributions.

---

## Layered Architecture

LuoYin is structured as a unidirectional 4-crate Cargo workspace (`luoyin-ledger` ⊂ `luoyin-runtime` ⊂ `luoyin-daemon` ⊂ `luoyin-cli`). Downstream projects can embed any layer at **compile time** into a single binary, or connect at **runtime** over the headless HTTP/SSE JSON boundary from any frontend or language.

```text
+-----------------------------------------------------------------------------+
|  Userspace / Downstream Applications & Distributions                        |
|  (Web UI / Desktop App / Domain CLI / Governance Frontends)                 |
+------------------------------------+----------------------------------------+
                                     |  Runtime boundary: HTTP/SSE JSON API
                                     |  (/api/ledgers/*, /api/chat, /api/provider/*)
+------------------------------------v----------------------------------------+
|  Layer 3: luoyin-daemon  (bin: luoyind | lib: build_router() + DaemonEngine)|
|  Headless HTTP/SSE syscall server; wires downstream CheckEvaluator and      |
|  GatePolicy hooks via DaemonEngine::with_extensions(...)                    |
+------------------------------------+----------------------------------------+
                                     |  Compile-time crate dependency
+------------------------------------v----------------------------------------+
|  Layer 2: luoyin-runtime           |  (Cargo feature: default = ["mcp"])    |
|  Thin Agent Loop | OpenAI Chat / Responses & Anthropic Messages + Mock      |
|  JSONL Audit Transcript | Read-Only Subagent | .claude-plugin Write Guard   |
|  Optional MCP Observation Bus (stdio + Streamable HTTP)                     |
+------------------------------------+----------------------------------------+
                                     |  Compile-time crate dependency
+------------------------------------v----------------------------------------+
|  Layer 0+1: luoyin-ledger          |  (Pure Sync: zero tokio / net / LLM)   |
|  gix Dual-Privilege Ledger (Ring 3 BranchHandle / Ring 0 MainGate)          |
|  Three-Light Gate | TOCTOU SHA-256 | VerifyQuote / Calc / DateDiff          |
|  Extension Slots: CheckEvaluator + restrict-only GatePolicy                 |
+-----------------------------------------------------------------------------+

  Reference Shell: luoyin-cli (bin: luoyin) — minimal headless CLI for local
  development, scripting, and native Git ABI inspection.
```

### Layer Selection Guide

| Use Case | Crate to Depend On | Dependency & Boundary Characteristics |
| :--- | :--- | :--- |
| Pure synchronous Git fact ledger, deterministic verification, and native-Git auditability | `luoyin-ledger` | Strictly synchronous; **zero `tokio`, zero networking stack, zero LLM code** |
| Embed an AI drafting loop, tool bus, and audit transcript in a Rust host | `luoyin-runtime` | Compile with `--no-default-features` to strip the MCP bus for air-gapped environments |
| Build a single-binary domain service or connect a separate frontend (Web / Tauri / CLI) | `luoyin-daemon` | Reuse `build_router()` and `DaemonEngine::with_extensions(...)`, or run `luoyind serve --port 0` |
| Local scripting, diagnostics, and end-to-end native `git` ABI verification | `luoyin-cli` | Minimal headless CLI with stable exit codes (`0..7`, `130`) and `--json` output |

---

## Key Capabilities in `v0.1.0`

### 1. Deterministic Fact Ledger & Native-Git ABI (`luoyin-ledger`)
- **Type-level privilege separation**: Ring 3 (`BranchHandle`) can only mutate non-`main` working branches; Ring 0 (`MainGate`) handles main-chain sealing and is excluded at the type level from `ToolContext`, `ToolRegistry`, and all model-callable tool execution paths.
- **Three-light verification gate & TOCTOU re-check**: State machine with `PASS`, `UNVERIFIED`, and `FAIL` outcomes (no fail-open path). `FAIL` blocks merging; non-empty `UNVERIFIED` findings require explicit acknowledgement (while zero-claim records stay honestly marked `UNVERIFIED` without forcing redundant checkmarks). At seal time, `MainGate` re-verifies source files against live SHA-256 digests under read-only `SourceRoot` to catch tampering between review and merge.
- **Built-in physical-axiom evaluators**: Read-only `SourceRoot` paired with `VerifyQuote` (exact substring and SHA-256 check), `Calc` (deterministic arithmetic), and `DateDiff` (calendar-day delta and window checks). `CheckSpec` uses `#[serde(deny_unknown_fields)]` so misspelled expectation fields fail explicitly rather than being silently ignored.
- **Tripartite postings & dual timelines**: Supports `Posting-Kind: entry | estimate-change | correction`, separates business occurrence time (`Occurred-At`) from posting confirmation time (`Confirmed-At`), anchors corrections (`Corrects-Commit`) to the `main` first-parent chain without mutating prior records, and checks `.git/config` `ledger.lastKnownMain` before sealing to reject external history rewrites.
- **Native-Git auditable persistence**: Implemented in pure Rust via `gix` (no `git` subprocess required at runtime) with in-memory ODB dry-run merge previews, CAS dual-parent merges, `refs/notes/verify` anchored on the proposal branch HEAD (`<merge_commit>^2`), and round-trip passthrough for downstream `X-<Distro>-*` trailers.
- **Two kernel extension slots**: Composable synchronous `CheckEvaluator` implementations for custom deterministic verifiers, plus restrict-only `GatePolicy` hooks (default `NoopPolicy`) that can add stricter checks without overriding kernel `FAIL` blocks or physical invariants.
- **Optional host tool-admission slot**: `DaemonEngine::with_extensions_and_tool_policy` accepts a restrict-only `ToolPolicy` that can hide specific model-visible tools (for example optional/MCP tools) before each turn. With no policy, behavior is unchanged; policy implementations belong to hosts/distributions and cannot add tools or relax kernel invariants.

### 2. Thin Cognitive Runtime & Optional Peripheral Bus (`luoyin-runtime`)
- **Standard LLM wire protocols + Mock**: Supports OpenAI Chat (including streaming `<think>...</think>` separation), OpenAI Responses, Anthropic Messages, and an offline `Mock` provider, plus a 5-second non-retrying `probe_models` check that redacts credentials from errors.
- **Prompt cache discipline & derived compaction**: Preserves a static leading system prefix; persists full append-only JSONL transcripts outside ledger repos; supports tiered LLM semantic compaction with a deterministic fallback, emitting paired `User + Assistant` derived summaries explicitly marked as non-authoritative views.
- **Read-only non-recursive subagent**: Enforced across three layers (`ToolContext::into_subagent_read_only_context`, `ToolRegistry::read_only_for_subagent`, and `ToolExecutor::new_read_only`), supports optional `model` alias routing, and filters out external MCP tools that do not explicitly declare read-only semantics (`readOnlyHint` / `read_only`).
- **`.claude-plugin` write guard & optional authoring**: Mounted plugins (`skills/` and `sources/`) are read-only by default. When a host explicitly registers `tools/optional/plugin_author.rs`, direct writes to `sources/` and `.mcp.json` remain blocked by the kernel.
- **Optional MCP observation bus (`default = ["mcp"]`)**: Supports both `stdio` and `Streamable HTTP` (handling `application/json` and `text/event-stream` SSE responses plus `Mcp-Session-Id`), loads plugin-level and workspace-level (`<data_dir>/.mcp.json`) configs, redacts `env` and `headers` in `Debug` output, spills large payloads to disk, and keeps observation outputs isolated from verification `PASS` status.

### 3. Headless Syscall Daemon & Multi-Model Routing (`luoyin-daemon`)
- **Pure JSON/SSE HTTP API**: Exposes `/api/health`, `/api/workspace/status`, `/api/ledgers/*`, `/api/sources/*`, `/api/chat` (SSE streaming with concurrency, cancellation, and epoch guards), `/api/reset`, `/api/sessions/*`, `/api/attachments/*`, `/api/operator`, and `/api/mcp/reload`.
- **Runtime provider switching & profile routing**: `/api/provider/{config,probe,profiles*}` supports live provider switching, local `<data_dir>/provider_profiles.json` storage (read-only `GET` endpoints create no directories/files and return only masked key metadata), and automatic wiring of saved profiles into `subagent_providers` aliases (explicitly registered providers take precedence).

---

## Quick Start

> Prerequisites: Rust `>= 1.95` (2024 edition), plus standard `git` for step 7 if you want to inspect the on-disk ABI directly (LuoYin itself does not shell out to `git`).

### 1. CLI End-to-End Loop: Draft → Verify → Human Seal → Native `git` Audit

The example below uses `bash` (on Windows PowerShell, adjust variable assignment and JSON quoting accordingly):

```bash
# 1) Create a read-only primary source file
mkdir -p ./demo-sources
cat <<'EOF' > ./demo-sources/record.txt
Header: Reference Statement
Amount: 250.00 EUR
Date: 2026-06-01
EOF

# 2) Build the reference CLI
cargo build -p luoyin-cli --bin luoyin
LUOYIN=./target/debug/luoyin

# 3) Create a ledger and set LEDGER_ID to the full UUID from `ledger.ledger_id`
#    (Note: `luoyin` CLI subcommands accept either the full UUID or a unique 8-char prefix.
#    The Git repo is stored on disk at `./demo-data/ledgers/audit-demo`, with `ledger.id`
#    in `.git/config` recording the full UUID.)
$LUOYIN --data-dir ./demo-data ledger create audit-demo --json
LEDGER_ID=<full-ledger-uuid>

# 4) Inspect the read-only source and draft content on a Ring 3 working branch
$LUOYIN --data-dir ./demo-data --source-dir ./demo-sources source read record.txt
$LUOYIN --data-dir ./demo-data branch create --ledger "$LEDGER_ID" draft-1
$LUOYIN --data-dir ./demo-data branch write \
  --ledger "$LEDGER_ID" --branch draft-1 \
  --path entry.md --content "Verified amount: 250.00 EUR"

# 5a) Save the merge proposal and deterministic CheckSpec claims under `.git/proposals/`
$LUOYIN --data-dir ./demo-data branch propose \
  --ledger "$LEDGER_ID" --branch draft-1 \
  --kind entry --occurred-at 2026-06-10T10:00:00Z \
  --summary "verify quote and arithmetic" \
  --claims-json '[{"kind":"verify_quote","id":"q1","rel_path":"record.txt","quote":"Amount: 250.00 EUR"},{"kind":"calc","id":"c1","expression":"200 + 50","expected_result":"250"}]'

# 5b) Run an in-memory ODB dry-run merge, execute deterministic verification, and persist `refs/notes/verify`
$LUOYIN --data-dir ./demo-data --source-dir ./demo-sources review \
  --ledger "$LEDGER_ID" --branch draft-1

# 6) Ring 0 human confirm-and-merge onto `main` (re-checks live source SHA-256 against TOCTOU drift)
$LUOYIN --data-dir ./demo-data --source-dir ./demo-sources merge \
  --ledger "$LEDGER_ID" --branch draft-1 \
  --kind entry --occurred-at 2026-06-10T10:00:00Z \
  --subject "seal verified entry" --confirmed-by auditor-1

# 7) Inspect the ledger ID, sealed trailers, and verification report using only native `git`
#    (The report is anchored on the proposal branch HEAD, preserved as `main^2`.)
git -C ./demo-data/ledgers/audit-demo config --local --get ledger.id
git -C ./demo-data/ledgers/audit-demo log --first-parent -n 1 --format=%B main
git -C ./demo-data/ledgers/audit-demo notes --ref=verify show main^2
```

### 2. Run the Headless HTTP/SSE Daemon (`luoyind`)

```bash
# `--port 0` binds an OS-assigned ephemeral port and prints `luoyind listening on http://127.0.0.1:<PORT>`
cargo run -p luoyin-daemon --bin luoyind -- serve \
  --port 0 --data-dir ./demo-data --source-dir ./demo-sources

# Health check using the printed port:
curl -s http://127.0.0.1:<PORT>/api/health
```

### 3. Build Checks & Feature-Trimmed Verification

```bash
# Workspace check, strict Clippy, and full test suite
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Verify without the optional MCP observation bus (air-gapped build)
cargo test --workspace --no-default-features

# Confirm `luoyin-ledger` stays free of tokio, networking, and LLM dependencies
cargo tree -p luoyin-ledger -e normal
```

---

## Status, Scope & Non-Goals

- **Release maturity**: `v0.1.0` is the initial open-source kernel release. The on-disk Git ABI (repository layout, `.git/config` keys, Commit Trailers, and `refs/notes/verify`) is designed for long-term stability and native `git` auditability; however, internal Rust crate APIs may still evolve before `1.0`.
- **Not a legal e-signature / does not replace human judgment**: LuoYin provides deterministic fact verification and a **confirm-and-record** audit trail. It is **not** a legally binding electronic signature or judicial certification system, and it does **not** replace human professional judgment or statutory accountability.
- **Explicit non-goals**: The kernel intentionally does not ship a graphical user interface or interactive product REPL, does not embed single-industry business rules or workflow scripts, and does not replace upstream identity, RBAC, or enterprise authorization systems.

---

## Documentation & License

- **[INVARIANTS.md](./INVARIANTS.md)**: Kernel invariants, on-disk ABI specification, privilege boundaries, and extension slot contracts (authoritative reference).
- **[AGENTS.md](./AGENTS.md)**: Core architectural principles, repository boundaries, and verification checklist for contributors and coding agents.
- **[CHANGELOG.md](./CHANGELOG.md)**: Release history and `v0.1.0` release notes.
- **[LICENSE](./LICENSE)**: Licensed under the **GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)**.
