# `AGENTS.md` — `luoyin` 仓内协作与施工指南

本文档面向所有参与 `luoyin`（落印）开发的 AI Agent 与人类维护者。动笔写任何代码前，必须先阅读 [INVARIANTS.md](./INVARIANTS.md)。

---

## 零、最高准则：三条第一性原理

所有架构设计、代码实现、接口抽象与取舍决策，必须无条件服从以下三条第一性原理：

### 1. 智能水电化（要素供给）
推理智能已转变为按量结算的标准化公用事业，能力单调增强、边际成本单调递减。架构必须顺应这一斜率，用廉价动态算力替代人工静态规则，杜绝编写随底模迭代而迅速贬值的“天花板代码”。

### 2. 人机带宽倒置（主客分工）
人类受限于极短上下文、高波动注意力、低检索带宽与生理休眠，在纯信息处理与高维推理上已系统性落后于人工智能大模型。架构必须终止“低带宽规训高带宽”的逆向控制，把核心认知与调度交还人工智能运行时，人类退守物理传感、操作执行与权责承载。

### 3. 生产关系原生重构（范式边界）
为迁就旧生产力而生的流程规训、防呆机制与数据形态，天生排斥新生产力，强行拼装只会制造结构性内耗。彻底停止对旧架构的渐进改良与补丁兼容，直接以新生产力为原点重写极薄运行时、上游标准件与客观验证闭环。

> **总纲**：**以廉价递增的人工智能算力为认知主体，清退针对人类局限设计的静态规训，按新生产力原生重建运行时与数据底座。**

---

## 1. 一句话定位与工作区地图

`luoyin` 是用纯 Rust 编写的通用底层事实账本与极薄认知内核（机制与策略分离，零行业预设）。

```text
luoyin/
├── Cargo.toml                  # 4-crate Workspace 根配置（edition 2024, unsafe_code = "forbid"）
├── INVARIANTS.md               # 内核宪法、十年稳定落盘 ABI 与 Kernel 槽位契约（最高真源）
├── AGENTS.md                   # 本文件：开发边界、依赖门禁与验证规范
├── README.md                   # 项目概览与路线图
└── crates/
    ├── luoyin-ledger/          # Layer 0+1: 纯同步确定性事实账本、三灯验真、CheckEvaluator & GatePolicy
    ├── luoyin-runtime/         # Layer 2: 极薄 Agent Loop、LLM 协议、JSONL 轨迹、只读 subagent、可选 mcp
    ├── luoyin-daemon/          # Layer 3: 无头 HTTP/SSE Syscall 守护进程 (luoyind) + build_router()
    └── luoyin-cli/             # Userspace Ref: BusyBox 级最小开发验证壳 (luoyin)
```

---

## 2. 不可违背的施工红线

1. **零行业词汇与零软规训**：
   - 仓内代码、注释、测试样例、System Prompt 与工具描述中，**禁止出现任何特定行业私有词汇、业务草稿模板、流程说教或行业盲测题库**。
   - 实体名一律使用中立词汇 `ledger`（`LedgerRepo`、`ledger_workspace` / `ledger_read` / `ledger_write` / `ledger_edit`、`/api/ledgers/*`）。
2. **依赖边界硬门禁**：
   - `luoyin-ledger`：**严禁引入任何 LLM SDK、`tokio` / async runtime 或网络栈依赖**。每次修改 `luoyin-ledger` 依赖后，必须检查 `Cargo.lock` / `cargo tree -p luoyin-ledger` 确认零异步、零网络、纯同步。
   - `luoyin-runtime`：`mcp` 必须保持为可裁剪 Cargo feature（`default = ["mcp"]`），每次改动后必须同时通过默认特性与 `--no-default-features` 双模式检查。
3. **特权与观察域隔离**：
   - `MainGate` 永不进入 `ToolContext`、`ToolRegistry` 或任何模型可调用工具执行路径。
   - 附件、图像与 MCP 观察总线返回内容严禁直通 `PASS` 绿灯。
4. **十年稳定落盘 ABI 冻结**：
   - 任何涉及 `.git/config` 键（`ledger.id`、`ledger.lastKnownMain`）、`refs/notes/verify`、`.git/proposals/`、默认邮箱 `ledger@localhost` 以及 Commit Trailers（`Posting-Kind`、`Occurred-At`、`Corrects-Commit`、`Confirmed-By`、`Confirmed-At`、`Verified-Summary`、`Verified-Report-Sha256`、`Session-Ref`、`X-<Distro>-*`）的实现，必须与 [INVARIANTS.md](./INVARIANTS.md) 逐字对齐，并保证标准 `git` 命令可直接读取验证。
5. **反过度工程（宁薄勿厚）**：
   - 不提前发明不需要的抽象层、插件沙盒或配置 DSL；
   - 不针对假想恶意攻击者堆叠对抗防御代码和冗余测试；
   - 严禁整块拷贝粘贴外部仓库源码，所有模块必须按分层契约干净重写并通过不变量测试。
   - 任何外部只读参考仓库均严禁修改、严禁直接作为路径/git 依赖纳入本仓构建。

---

## 3. 分步施工路线图与阶段门禁

严格按序逐层推进，**当前阶段所有编译与不变量测试跑绿并经审阅确认后，再进入下一阶段**：

- **Step 0 · 立仓立宪**：初始化 Git 仓库、4-crate 空 Workspace 骨架、`INVARIANTS.md` / `AGENTS.md` / `README.md`，验证 `cargo check --workspace` 绿灯。
- **Step 1 · 筑事实核 (`luoyin-ledger`)**：实现纯 Rust `gix` 双权账本、内存 ODB 干跑合并预览、CAS 双父合入、单调防重写、会计三分法与双时间轴投影、`refs/notes/verify`、三灯门禁、内置物理公理驱动（`SourceRoot` + `VerifyQuote` / `Calc` / `DateDiff`）、`CheckEvaluator`、`GatePolicy`（含 `NoopPolicy`）与 `X-<Distro>-*` Trailer 透传；跑通全套纯同步不变量测试并核验 `Cargo.lock` 零 `tokio` / 零网络依赖。
- **Step 2 · 筑认知核 (`luoyin-runtime`)**：实现极薄 Agent Loop、OpenAI Chat / OpenAI Responses / Anthropic Messages 协议 + 离线 Mock、Prompt Cache 静态前缀律、阶梯压缩、仓外 JSONL 完整轨迹、只读不可递归 `subagent`、`.claude-plugin` 只读挂载与写保护、`#[cfg(feature = "mcp")]` 观察总线、以及可选装配工具 `tools/optional/plugin_author.rs`、可配置 `OPERATOR.md` 与 `RuntimeProfile`；验证默认与 `--no-default-features` 双模式全绿。
- **Step 3 · 筑 Syscall (`luoyin-daemon`)**：实现 `luoyind serve --port 0`、`build_router()` 与 `/api/ledgers/*`、`/api/chat` HTTP/SSE 接口及端到端测试。
- **Step 4 · 筑参考壳 (`luoyin-cli`)**：实现 BusyBox 级最小验证外壳，跑通“起草 → 验真 → 人类落印合入 → 双时间轴投影”端到端链路。

---

## 4. 常用验证命令

```powershell
# 全工作区检查
cargo check --workspace

# 裁剪特性检查（验证 luoyin-runtime 无 MCP 可独立编译）
cargo check -p luoyin-runtime --no-default-features

# 全工作区测试（随各 Step 逐步引入测试后执行）
cargo test --workspace

# 依赖隔离核验（确认 luoyin-ledger 零 tokio / 零网络依赖）
cargo tree -p luoyin-ledger
```
