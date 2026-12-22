[English](./README.md) | [简体中文](./README.zh-CN.md)

# LuoYin（落印）

> **朱印既定，落章无悔。**

LuoYin 是一个用纯 Rust 编写的、行业中立的**确定性事实账本与极薄认知内核**（`edition = "2024"`, `rust-version = "1.95"`, `unsafe_code = "forbid"`）。

它面向需要结合**AI 高带宽起草**、**基于原始真源的确定性验真**以及**人类权责确认与留痕审计**的工作流。

LuoYin 遵循**机制与策略分离（separation of mechanism and policy）**：内核只沉淀跨领域通用的确定性账本机制、验真原语与极薄认知循环，将领域规则与组织治理完整留给下游应用与发行版：

- **领域层（下游构建）**：法律合规、财务审计、科研实验、保险核赔、工程与安全事故调查等高责任工作流；
- **治理层（下游构建）**：单人本地轻确认、团队审校流程，或多人会签与强合规发行版。

---

## 分层架构

LuoYin 采用单向依赖的 4-crate Cargo Workspace（`luoyin-ledger` ⊂ `luoyin-runtime` ⊂ `luoyin-daemon` ⊂ `luoyin-cli`）。下游既可在**编译期**按需嵌入单一二进制，也可在**运行期**通过无头 HTTP/SSE JSON 边界对接任意语言或前端界面。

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

### 按需取用选型表

| 使用场景 | 引入的 Crate | 依赖与边界特征 |
| :--- | :--- | :--- |
| 仅需要纯同步 Git 事实账本、确定性验真与原生 `git` 可审计落盘 | `luoyin-ledger` | 纯同步确定性；**零 `tokio`、零网络栈、零 LLM 代码** |
| 在 Rust 宿主中内嵌 AI 起草循环、工具总线与审计轨迹 | `luoyin-runtime` | 可通过 `--no-default-features` 裁掉 MCP 外设总线（适配离网环境） |
| 组装单二进制行业服务或对接独立前端（Web / Tauri / CLI） | `luoyin-daemon` | 复用 `build_router()` 与 `DaemonEngine::with_extensions(...)`，或直接运行 `luoyind serve --port 0` |
| 本地脚本编排、开发排障与原生 `git` ABI 端到端抽检 | `luoyin-cli` | 极薄无头参考 CLI，提供稳定退出码（`0..7`、`130`）与 `--json` 输出 |

---

## `v0.1.0` 核心能力

### 1. 确定性事实账本与原生 `git` ABI (`luoyin-ledger`)
- **类型级双权隔离**：Ring 3 (`BranchHandle`) 仅能写非 `main` 工作分支；Ring 0 (`MainGate`) 专司主链落印，并在类型边界上被排除在 `ToolContext`、`ToolRegistry` 以及所有模型可调用工具执行路径之外。
- **三灯验真门禁与 TOCTOU 复核**：`PASS`、`UNVERIFIED`、`FAIL` 三态状态机无 fail-open 路径；`FAIL` 硬阻断合入；非空 `UNVERIFIED` 项须显式知情确认（0 项纯记录仍诚实记为 `UNVERIFIED` 且不强制冗余打勾）。合入瞬间 `MainGate` 按实时 SHA-256 复核只读 `SourceRoot` 下的真源文件，拦截预览与落印之间的真源篡改。
- **内置物理公理求值器**：原址只读 `SourceRoot` 搭配 `VerifyQuote`（精确子串与 SHA-256 校验）、`Calc`（确定性算术求值）与 `DateDiff`（日历天差与窗口校验）。`CheckSpec` 启用 `#[serde(deny_unknown_fields)]`，拼错的期望值字段会显式报错而不会被静默丢弃。
- **会计三分法与双时间轴**：支持 `Posting-Kind: entry | estimate-change | correction`，分离业务发生时间（`Occurred-At`）与过账确认时间（`Confirmed-At`），红字冲正（`Corrects-Commit`）锚定 `main` 第一父链且保留原记录；合入前校验 `.git/config` 中的 `ledger.lastKnownMain` 以阻断外部历史重写。
- **原生 `git` 可审计落盘**：基于纯 Rust `gix` 实现（运行期不调用 `git` 子进程），支持纯内存 ODB 干跑合并预览、CAS 双父合入、锚定在提案分支 HEAD（`<merge_commit>^2`）的 `refs/notes/verify`，以及下游 `X-<Distro>-*` 扩展 Trailer 原样透传。
- **双内核扩展槽位**：支持注册纯同步可组合的 `CheckEvaluator` 扩展确定性验真器，并提供只允许收紧的 `GatePolicy` 钩子（默认 `NoopPolicy`），无法推翻内核 `FAIL` 阻断与物理底线。
- **可选宿主工具准入槽位**：`DaemonEngine::with_extensions_and_tool_policy` 接受只收紧的 `ToolPolicy`，可在每回合前隐藏特定模型可见工具（如可选/MCP 工具）。不提供策略时行为不变；策略实现归宿主/发行版，不能新增工具或放宽内核不变量。

### 2. 极薄认知核与可选外设总线 (`luoyin-runtime`)
- **标准 LLM 协议 + 离线 Mock**：支持 OpenAI Chat（含流式 `<think>...</think>` 思考分离）、OpenAI Responses、Anthropic Messages 及离线 `Mock` Provider；内置 5 秒不重试的 `probe_models` 连通性探针（报错信息自动脱敏密钥）。
- **Prompt Cache 前缀律与派生压缩**：保持静态系统前缀；仓外追加写完整 JSONL 审计轨迹且永不删改；支持阶梯 LLM 语义压缩与确定性降级兜底，压缩结果以成对 `User + Assistant` 派生视图呈现并明确标注非权威账本事实。
- **只读不可递归 Subagent**：由 `ToolContext::into_subagent_read_only_context`、`ToolRegistry::read_only_for_subagent` 与 `ToolExecutor::new_read_only` 三道防线共同约束；支持可选 `model` 别名路由，并过滤未显式声明只读语义（`readOnlyHint` / `read_only`）的外部 MCP 工具。
- **`.claude-plugin` 写保护与可选装配工具**：已挂载插件（`skills/` 与 `sources/`）默认只读；即使宿主显式注册 `tools/optional/plugin_author.rs`，内核仍持续阻断对 `sources/` 与 `.mcp.json` 的直接写操作。
- **可选 MCP 观察总线（`default = ["mcp"]`）**：同时支持 `stdio` 与 `Streamable HTTP`（兼容 `application/json`、`text/event-stream` SSE 响应及 `Mcp-Session-Id`），支持加载插件级与工作区级（`<data_dir>/.mcp.json`）配置，`Debug` 输出自动脱敏 `env` 与 `headers`，大响应自动落盘 spill，且观察域输出与验真域 `PASS` 状态物理隔离。

### 3. 无头 Syscall 守护进程与多模型路由 (`luoyin-daemon`)
- **纯净 JSON/SSE HTTP 接口**：暴露 `/api/health`、`/api/workspace/status`、`/api/ledgers/*`、`/api/sources/*`、`/api/chat`（SSE 流式输出及并发 / 取消 / epoch 护栏）、`/api/reset`、`/api/sessions/*`、`/api/attachments/*`、`/api/operator` 与 `/api/mcp/reload`。
- **运行时模型热切与多 Profile 路由**：`/api/provider/{config,probe,profiles*}` 支持运行时热切、本地 `<data_dir>/provider_profiles.json` 存储（只读 `GET` 不创建任何目录或文件，且仅返回脱敏密钥信息），并将已保存的 Profile 自动接线为 `subagent_providers` 别名（显式注册的 Provider 优先）。

---

## 快速开始（Quick Start）

> 前置要求：Rust `>= 1.95`（2024 edition）；如需在第 7 步直接用原生 `git` 检查落盘 ABI，还需安装标准 `git`（LuoYin 运行时本身不调用 `git` 子进程）。

### 1. CLI 端到端闭环：起草 → 验真 → 人类落印 → 原生 `git` 审计

以下示例使用 `bash`（在 Windows PowerShell 下只需按习惯调整变量赋值与 JSON 引号转义）：

```bash
# 1) 准备一个只读原始真源文件
mkdir -p ./demo-sources
cat <<'EOF' > ./demo-sources/record.txt
Header: Reference Statement
Amount: 250.00 EUR
Date: 2026-06-01
EOF

# 2) 构建参考 CLI
cargo build -p luoyin-cli --bin luoyin
LUOYIN=./target/debug/luoyin

# 3) 创建账本，并将输出中 `ledger.ledger_id` 的完整 UUID 填入 LEDGER_ID
#    （注：`luoyin` CLI 子命令支持完整 UUID 或唯一 8 位前缀；账本 Git 仓库按名称落盘于
#    `./demo-data/ledgers/audit-demo`，其 `.git/config` 中的 `ledger.id` 记录该完整 UUID。）
$LUOYIN --data-dir ./demo-data ledger create audit-demo --json
LEDGER_ID=<完整 ledger_id UUID>

# 4) 查看只读真源，并在 Ring 3 工作分支起草内容
$LUOYIN --data-dir ./demo-data --source-dir ./demo-sources source read record.txt
$LUOYIN --data-dir ./demo-data branch create --ledger "$LEDGER_ID" draft-1
$LUOYIN --data-dir ./demo-data branch write \
  --ledger "$LEDGER_ID" --branch draft-1 \
  --path entry.md --content "Verified amount: 250.00 EUR"

# 5a) 将合并提案与确定性 CheckSpec 声明写入 `.git/proposals/`
$LUOYIN --data-dir ./demo-data branch propose \
  --ledger "$LEDGER_ID" --branch draft-1 \
  --kind entry --occurred-at 2026-06-10T10:00:00Z \
  --summary "verify quote and arithmetic" \
  --claims-json '[{"kind":"verify_quote","id":"q1","rel_path":"record.txt","quote":"Amount: 250.00 EUR"},{"kind":"calc","id":"c1","expression":"200 + 50","expected_result":"250"}]'

# 5b) 执行纯内存 ODB 干跑合并、运行确定性验真，并将报告持久化至 `refs/notes/verify`
$LUOYIN --data-dir ./demo-data --source-dir ./demo-sources review \
  --ledger "$LEDGER_ID" --branch draft-1

# 6) Ring 0 人类确认并落印合入 `main`（合入瞬间实时复核真源 SHA-256 防 TOCTOU 篡改）
$LUOYIN --data-dir ./demo-data --source-dir ./demo-sources merge \
  --ledger "$LEDGER_ID" --branch draft-1 \
  --kind entry --occurred-at 2026-06-10T10:00:00Z \
  --subject "seal verified entry" --confirmed-by auditor-1

# 7) 仅凭原生 `git` 审计账本 ID、主链 Trailers 与验真报告（报告锚定在提案分支 HEAD，即 `main^2`）
git -C ./demo-data/ledgers/audit-demo config --local --get ledger.id
git -C ./demo-data/ledgers/audit-demo log --first-parent -n 1 --format=%B main
git -C ./demo-data/ledgers/audit-demo notes --ref=verify show main^2
```

### 2. 启动无头 HTTP/SSE 守护进程 (`luoyind`)

```bash
# `--port 0` 由操作系统分配空闲端口，并在 stdout 首行打印 `luoyind listening on http://127.0.0.1:<PORT>`
cargo run -p luoyin-daemon --bin luoyind -- serve \
  --port 0 --data-dir ./demo-data --source-dir ./demo-sources

# 使用输出中的端口执行健康检查：
curl -s http://127.0.0.1:<PORT>/api/health
```

### 3. 编译检查与特性裁剪验证

```bash
# 全工作区检查、严格 Clippy 与全量测试
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 裁掉可选 MCP 观察总线（离网模式）测试
cargo test --workspace --no-default-features

# 核验 `luoyin-ledger` 零 tokio、零网络、零 LLM 依赖红线
cargo tree -p luoyin-ledger -e normal
```

---

## 现状、边界与非目标（Status, Scope & Non-Goals）

- **版本成熟度**：当前为 `v0.1.0` 初始开源内核版本。落盘 Git ABI（仓库目录结构、`.git/config` 键、Commit Trailers 与 `refs/notes/verify`）以长期稳定与原生 `git` 可审计为设计目标；但 Rust crate 内部 API 在 `1.0` 之前仍可能演进。
- **非法定电子签名 / 不替代人类判断**：LuoYin 提供的是确定性事实核验与**「确认·留痕（confirm-and-record）」**审计机制，**并非**法定电子签名或司法认证系统，也**不替代**人类的专业判断与法定责任。
- **明确非目标**：内核不内置图形用户界面或交互式产品 REPL，不内置单一行业业务规则或流程脚本，也不替代上游身份认证、RBAC 或企业级组织权限系统。

---

## 文档导航与开源协议

- **[INVARIANTS.md](./INVARIANTS.md)**：内核不变量、落盘 ABI 规范、权限隔离边界与扩展槽位契约（最高真源）。
- **[AGENTS.md](./AGENTS.md)**：核心架构原则、仓内开发边界与验证规范。
- **[CHANGELOG.md](./CHANGELOG.md)**：版本变更历史与 `v0.1.0` 发布说明。
- **[LICENSE](./LICENSE)**：本项目采用 **GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)** 开源发布。
