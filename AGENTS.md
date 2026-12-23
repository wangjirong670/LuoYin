# `AGENTS.md` — `LuoYin` 内核最高宪章与施工红线

> 本文档面向所有参与 `LuoYin`（落印）开发的 AI Agent 与人类维护者。`LuoYin` 是纯 Rust 编写的**领域中立底层事实账本与极薄认知内核**。动笔前必须先阅读 [INVARIANTS.md](./INVARIANTS.md)；凡与本文件冲突的方案，**直接一票否决**。

---

## 一、三条第一性原理

1. **智能水电化（要素供给）**：推理智能是能力单调增强、边际成本单调递减的公用事业。顺着能力斜率用动态算力替代人工静态规则，绝不编写随底模迭代迅速贬值的“天花板代码”。
2. **人机带宽倒置（主客分工）**：把高维认知、检索与工具调度交还 AI 运行时；人类聚焦物理传感、操作执行与权责承载，终止“低带宽规训高带宽”。
3. **生产关系原生重构（范式边界）**：清退迁就旧生产力的表单锁、流程规训与渐进补丁，以极薄运行时、开放标准件与确定性客观验证闭环原生重建底座。

> **总纲**：以廉价递增的 AI 算力为认知主体，清退针对人类局限的静态规训，原生重建极薄运行时与数据底座。

---

## 二、五条系统铁律（内核准入闸门）

整个生态严格按单向分层演进：`UI / Workbench` → `Distro` → `LuoYin (Kernel)`。**任何改动合入本仓前，必须通过以下五问，一票否决：**

1. **机制归内核，策略归发行版（Mechanism, not Policy）**：换到法律、财务或科研发行版，这个改动能否**一字不改**直接复用？内核只提供通用机制与正交槽位（`CheckEvaluator`、`GatePolicy`、`ToolPolicy`）；行业公式、口径与准入白名单一律归 Distro。
2. **用户态优先（Userspace-First）**：这件事是不是**只有内核才能守住原子性、并发一致或类型级权限隔离**？凡是能在用户态（Distro 挂在 `build_router()` 外层的路由、CLI 或前端侧车）完成的能力——尤其是**面向特定 GUI 表单的管理面板 CRUD**——一律拒绝进内核。
3. **单向依赖与单调收紧（One-Way & Monotonic）**：严禁前端/GUI 按钮需求倒灌直改内核接口；所有扩展槽位只能允许发行版**收紧权限或加严门禁**，绝不开后门放宽内核不变量。
4. **先下放，后上浮（Rule of Three）**：拿不准归属的能力**默认先放 Distro 层**。只有同时满足“至少 2 个不同领域/前端场景证明通用”且“放内核外会导致竞态或安全漏洞”时，才允许升格进内核。
5. **公开 Tag 不可变（Immutable Releases）**：已推送远端的公开 Tag 刻在石头上，**严禁删除或覆写**；发现膨胀或失误一律向前发新版本（含 breaking bump）。跨仓联调先用分支 + 本地 `[patch]`/`path` 跑通，再按 `Kernel → Distro → UI` 单向发版。

---

## 三、工作区地图

```text
luoyin/
├── Cargo.toml                  # 4-crate Workspace（edition 2024, unsafe_code = "forbid"）
├── INVARIANTS.md               # 内核宪法、十年稳定落盘 ABI 与槽位契约（唯一真源）
├── AGENTS.md                   # 本文件：第一性原理、内核准入铁律与施工红线
└── crates/
    ├── luoyin-ledger/          # Layer 0+1: 纯同步确定性事实账本、三灯验真、CheckEvaluator & GatePolicy
    ├── luoyin-runtime/         # Layer 2: 极薄 Agent Loop、LLM 协议、JSONL 轨迹、只读 subagent、可选 mcp、ToolPolicy
    ├── luoyin-daemon/          # Layer 3: 无头 HTTP/SSE Syscall 守护进程 (luoyind) + build_router()
    └── luoyin-cli/             # Userspace Ref: BusyBox 级最小开发验证壳 (luoyin)
```

---

## 四、不可违背的施工红线

1. **零行业词汇与零软规训**：
   - 代码、注释、测试夹具、System Prompt 与工具 `description` 中严禁出现特定行业词汇、草稿模板、流程说教或调用顺序规训；统一使用中立词 `ledger`（`LedgerRepo`、`ledger_workspace` / `ledger_read` / `ledger_write` / `ledger_edit`、`/api/ledgers/*`）。
   - 权限边界靠类型系统与确定性代码硬隔离，不靠口头提醒维持。
2. **依赖边界硬门禁**：
   - `luoyin-ledger`：**严禁引入任何 LLM SDK、`tokio` / async runtime 或网络栈依赖**；修改依赖后必跑 `cargo tree -p luoyin-ledger` 复核。
   - `luoyin-runtime`：`mcp` 保持可裁剪 Cargo feature（`default = ["mcp"]`），每次改动须通过默认与 `--no-default-features` 双检。
3. **特权与观察域隔离**：
   - `MainGate` 永不进入 `ToolContext`、`ToolRegistry` 或任何模型可调用路径。
   - 附件、图像与 MCP 观察总线返回内容严禁直通 🟢 `PASS`。
4. **十年稳定落盘 ABI 冻结**：
   - `.git/config` 键（`ledger.id`、`ledger.lastKnownMain`）、`refs/notes/verify`、`.git/proposals/`、默认邮箱 `ledger@localhost` 及 Commit Trailers（`Posting-Kind`、`Occurred-At`、`Corrects-Commit`、`Confirmed-By`、`Confirmed-At`、`Verified-Summary`、`Verified-Report-Sha256`、`Session-Ref`、`X-<Distro>-*`）必须与 [INVARIANTS.md](./INVARIANTS.md) 逐字对齐，且可被标准 `git` 命令直读验证。
5. **反过度工程与只读参考禁令**：
   - 宁薄勿厚：不提前造配置 DSL、插件沙盒或对抗假想恶意攻击者的冗余防御代码。
   - 严禁拷贝外部仓库源码或把外部只读参考仓作为依赖纳入构建。

---

## 五、常用验证命令

```powershell
cargo check --workspace
cargo check -p luoyin-runtime --no-default-features
cargo test --workspace
cargo tree -p luoyin-ledger
```
