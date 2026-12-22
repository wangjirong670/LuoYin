# Changelog

All notable changes to `luoyin` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.2] - 2026-12-23

### Added
- **Restrict-only tool admission slot**: `luoyin_runtime::ToolPolicy` + `ToolRegistry::apply_policy`; `DaemonEngine::with_extensions_and_tool_policy` optionally filters model-visible tools before each turn. Existing constructors keep unrestricted v0.1.1 behavior; host/distro code owns all policy decisions.

### Fixed
- **write_file protected-name aliases**: normalize Win32 trailing dots/spaces before checking protected first components, with unit and actual-write regression coverage.

### Changed
- Neutralized industry-specific words in existing test fixtures; no behavior change.

## [0.1.1] - 2026-12-21

### Fixed
- **Trailing TCP reset tolerance on SSE providers (`luoyin-runtime`)**:
  - `OpenAiChatProvider`: track `saw_finish_reason` and `saw_usage`, exit cleanly once both are observed, bound trailing post-`finish_reason` reads with a 200ms timeout, and treat trailing transport/decode errors (such as `WSAECONNRESET` from local HTTP/1.0 inference proxies) as normal stream completion instead of discarding completed output or tool calls.
  - `AnthropicMessagesProvider`: track `saw_stop_reason` from `message_delta`, exit cleanly on `message_stop` or after a 200ms post-stop grace window, and tolerate trailing transport resets once a non-empty `stop_reason` has been received.
  - `OpenAiResponsesProvider`: exit cleanly upon terminal `response.completed` / `response.incomplete` events (and `[DONE]`) and tolerate trailing stream errors after terminal completion.
  - Mid-stream disconnects before any terminal completion signal continue to emit `StreamEvent::Error` without fail-open degradation.
- Aligned workspace `repository` metadata URL to `https://github.com/wangjirong670/LuoYin`.

## [0.1.0] - 2026-12-21

Initial open-source kernel release of `luoyin` (落印) — a pure-Rust, domain-neutral fact ledger and thin cognitive kernel built with strict separation of mechanism and policy (`edition = "2024"`, `rust-version = "1.95"`, `unsafe_code = "forbid"`).

### Added

#### Layer 0+1 · Deterministic Fact & Verification Kernel (`luoyin-ledger`)
- Pure-Rust `gix` dual-privilege ledger separating Ring 3 working branches (`BranchHandle`) from Ring 0 human-sealed main chain writes (`MainGate`).
- Zero-disk-write in-memory ODB dry-run merge preview and CAS dual-parent merge sealing onto `refs/heads/main`.
- Three-light verification gate (`PASS / UNVERIFIED / FAIL`) with live TOCTOU SHA-256 re-verification against read-only `SourceRoot` at seal time.
- Built-in universal physical-axiom evaluators: `VerifyQuote`, `Calc`, and `DateDiff`, with `#[serde(deny_unknown_fields)]` on `CheckSpec` to reject misspelled expectation fields rather than silently dropping them.
- Accounting tripartite posting model (`Posting-Kind: entry | estimate-change | correction`), dual-timeline projection (`Occurred-At` event time vs `Confirmed-At` posting time), main-chain-anchored corrections (`Corrects-Commit`), and native Git Notes persistence under `refs/notes/verify` anchored on `<merge_commit>^2`.
- Two minimal Kernel extension slots: composable synchronous `CheckEvaluator` registry and restrict-only LSM-style `GatePolicy` (default `NoopPolicy`), plus round-trip passthrough for downstream `X-<Distro>-*` trailers.

#### Layer 2 · Thin Cognitive Runtime & Peripheral Bus (`luoyin-runtime`)
- Thin Agent Loop with Prompt Cache static prefix discipline, out-of-repo append-only JSONL audit transcripts, and tiered semantic/deterministic context compaction (paired `User + Assistant` derived summaries that never alter audit logs).
- Three standard wire protocols (`OpenAiChat` with streaming `<think>...</think>` separation, `OpenAiResponses`, and `AnthropicMessages`), an offline `Mock` provider, and a 5-second non-retrying `probe_models` connectivity probe without key echoing.
- Non-recursive read-only `subagent` with optional `model` alias routing and exact `anyOf` JSON Schema for `ledger_propose` claims.
- Read-only `.claude-plugin` mounting (`skills/` + `sources/`) with kernel write protection, plus opt-in userspace `tools/optional/plugin_author.rs`, configurable `OPERATOR.md`, and `RuntimeProfile`.
- Kconfig-gated `mcp` observation bus (`default = ["mcp"]`, removable via `--no-default-features`) supporting both `stdio` and `Streamable HTTP` (JSON + SSE responses, `Mcp-Session-Id`), redacted `Debug` output for `env`/`headers`, large-payload disk spill, and both plugin-level and workspace-level `.mcp.json` discovery.

#### Layer 3 · Headless HTTP/SSE Syscall Daemon (`luoyin-daemon`)
- Headless daemon binary `luoyind serve --port 0` and reusable Axum `build_router()` + `DaemonEngine::with_extensions(...)` for downstream single-binary embedding.
- Pure JSON/SSE HTTP syscalls: `/api/health`, `/api/workspace/status`, `/api/ledgers/*`, `/api/sources/*`, `/api/chat` (SSE streaming with concurrency, cancellation, and epoch guards), `/api/reset`, `/api/sessions/*`, `/api/attachments/*`, `/api/operator`, and `/api/mcp/reload`.
- Runtime provider management endpoints (`/api/provider/{config,probe,profiles*}`) with live provider hot-swapping, local `<data_dir>/provider_profiles.json` persistence, masked-only key views, and automatic `subagent_providers` alias wiring (explicit registrations take precedence).

#### Reference Userspace Shell (`luoyin-cli`)
- BusyBox-grade minimal verification CLI (`luoyin`) covering `status`, `ledger`, `branch`, `review`, `merge`, `source`, `chat`, and `serve`, with `--json` output and stable exit codes (`0..7`, `130`).

#### Release Packaging & CI
- Full `AGPL-3.0-only` license (`LICENSE`), crates.io-compatible workspace/crate release metadata, formal `README.md`, and GitHub Actions CI workflow (`.github/workflows/ci.yml`).

### Security & Invariants
- **Model cannot write facts**: `MainGate` is excluded at the type level from `ToolContext`, `ToolRegistry`, and all model-callable tool execution paths.
- **Monotonic history protection**: `MainGate::confirm_and_merge_with_policy` validates `current_main_oid` against `.git/config` `ledger.lastKnownMain` before invoking `GatePolicy`, blocking external history rewrites.
- **Three-layer read-only subagent defense**: `ToolContext::into_subagent_read_only_context`, `ToolRegistry::read_only_for_subagent`, and `ToolExecutor::new_read_only` all enforce `subagent_read_only_allowed()`, stripping external MCP tools that do not explicitly declare read-only semantics (`readOnlyHint` / `read_only`).
- **Observation vs verification isolation**: Attachments, images, and MCP outputs never bypass deterministic verification to reach `PASS`.
- **Zero plaintext key leakage & zero side-effect reads**: Read-only `GET` provider endpoints and `status` commands never create `<data_dir>` or files, and never return raw `api_key` values.
- **Dependency isolation**: `luoyin-ledger` contains zero `tokio`, zero networking stack, and zero LLM dependencies.

### Verification Baseline
- `cargo check --workspace`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`
- `cargo test --workspace --no-default-features`
- `cargo tree -p luoyin-ledger -e normal` (verified synchronous-only, zero async/network/LLM)

[0.1.1]: https://github.com/wangjirong670/LuoYin/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/wangjirong670/LuoYin/releases/tag/v0.1.0
