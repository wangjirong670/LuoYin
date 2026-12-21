# `luoyin`（落印）内核宪法与不变量规范

> 本文档是 `luoyin` 仓库的最高设计契约。任何新功能、重构、优化或扩展都不得违背下列第一性原理、不变量、分层依赖边界、十年稳定落盘 ABI 与 Kernel 槽位契约。

---

## 0. 三条第一性原理（最高准则）

### 1. 智能水电化（要素供给）
推理智能已转变为按量结算的标准化公用事业，能力单调增强、边际成本单调递减。架构必须顺应这一斜率，用廉价动态算力替代人工静态规则，杜绝编写随底模迭代而迅速贬值的“天花板代码”。

### 2. 人机带宽倒置（主客分工）
人类受限于极短上下文、高波动注意力、低检索带宽与生理休眠，在纯信息处理与高维推理上已系统性落后于人工智能大模型。架构必须终止“低带宽规训高带宽”的逆向控制，把核心认知与调度交还人工智能运行时，人类退守物理传感、操作执行与权责承载。

### 3. 生产关系原生重构（范式边界）
为迁就旧生产力而生的流程规训、防呆机制与数据形态，天生排斥新生产力，强行拼装只会制造结构性内耗。彻底停止对旧架构的渐进改良与补丁兼容，直接以新生产力为原点重写极薄运行时、上游标准件与客观验证闭环。

> **总纲**：**以廉价递增的人工智能算力为认知主体，清退针对人类局限设计的静态规训，按新生产力原生重建运行时与数据底座。**

---

## 1. 定位与边界：机制与策略分离

`luoyin` 是用纯 Rust 构建的通用底层事实与认知内核，服务于所有“**AI 高带宽起草 + 强现实确定性验真 + 人类高责任拍板审计**”的专业工作流。

内核严格遵循 **Linux Kernel 哲学（机制与策略分离）**，将两维生态完全留给下游社区发行版自由组合：

- **横向行业线（下游策略）**：法律合规、财务审计、科研实验、保险核赔、工程与安全事故调查等高责任专业领域；
- **纵向治理线（下游策略）**：从单人本地轻确认（Arch 级）、专业团队稳定运行（Debian 级）到多人会签/数字签名/强合规部署（RedHat 级）。

### 1.1 坚决不进 Kernel 黑名单

以下内容永久禁止合入本仓库任何 crate：

1. **行业私货与流程说教**：任何特定行业术语、草稿模板、行业 Prompt 规范说教、行业评估或盲测题库；
2. **行业验真实现**：任何具体行业的业务规则验真器（例如法条校验、借贷平衡校验、专业公式脚本等）——下游通过 `CheckEvaluator` 槽位自行装配；
3. **组织治理与业务系统集成**：RBAC、OAuth/SSO、审批流引擎、CA 电子签章、远端同步/分布式集群、ERP/OA 等外部业务系统集成；
4. **产品级前端 UI**：`luoyin-cli` 永远停留在 BusyBox 级最小开发验证参考壳定位；
5. **过度工程与假想对抗**：不针对理论恶意攻击者堆叠防御性代码、沙盒套娃与对抗测试；保持内核薄、硬、可证明。

---

## 2. 四层 Workspace 架构与依赖铁律

依赖方向严格单向：`luoyin-ledger` ← `luoyin-runtime` ← `luoyin-daemon` ← `luoyin-cli`。禁止任何反向依赖或跨层泄露。

| 层级 | Crate | 定位 | 硬约束 |
| :--- | :--- | :--- | :--- |
| **Layer 0+1** | `luoyin-ledger` | 事实账本、确定性验真与 Kernel 扩展槽位 | **铁律：零 LLM、零 `tokio`、零网络**；纯同步确定性；纯 Rust `gix`（零网络裁剪） |
| **Layer 2** | `luoyin-runtime` | 极薄认知循环与只读外设观察总线 | 依赖 `luoyin-ledger`；`mcp` 作为 Kconfig Cargo feature（`default = ["mcp"]`），支持 `--no-default-features` 裁剪编译 |
| **Layer 3** | `luoyin-daemon` | 无头 HTTP/SSE Syscall 守护进程（`luoyind`） | 暴露可复用的 `build_router()` 与 `/api/ledgers/*`、`/api/chat` 纯净 JSON/SSE 接口 |
| **Userspace Ref** | `luoyin-cli` | BusyBox 级最小参考验证壳（`luoyin`） | 仅用于开发期调试与端到端链路验证，不承载产品级交互与业务逻辑 |

---

## 3. 核心第一性原理与不变量

### 不变量 I：智能水电化与反软规训铁律

- 内核只提供正交原语工具，并用客观契约陈述输入输出与物理红线。
- 严禁在源码、System Prompt、工具 `description` 或错误文案中塞入行业业务规则、草稿格式模板或工具调用顺序说教。
- 角色与偏好边界清晰剥离：个人偏好文件默认 `OPERATOR.md`（允许配置自定义文件名或完全关闭）；中性角色头通过极薄 `RuntimeProfile` 注入；`plugin_author` 降级为可选装配工具（`tools/optional/plugin_author.rs`），不作为强制内核组件。

### 不变量 II：双权隔离——模型写不到事实

- 账本严格区分两级特权环：
  - **Ring 3 (`BranchHandle`)**：模型与草稿起草路径可触达的隔离工作分支与提案草稿区；
  - **Ring 0 (`MainGate`)**：唯一持有 `main` 事实主链落印合入权限的内核门禁。
- **类型级隔离铁律**：`MainGate` 严禁进入 `ToolContext`、`ToolRegistry` 或 `luoyin-runtime` 的任何工具执行路径。
- **合入物理底线**：合入必须经内存 ODB 干跑预览、CAS 双父合入（保留提案分支血缘）、以及基于 `ledger.lastKnownMain` 的单调防重写校验（严禁历史回退或静默覆盖）。

### 不变量 III：确定性验真三灯门禁

- 验真状态机仅包含三态：`PASS`、`UNVERIFIED`、`FAIL`。
- **三大内置通用物理公理驱动**（不依赖任何行业假设）：
  1. 原址只读 `SourceRoot` + `VerifyQuote`（原文精确引文核验）；
  2. `Calc`（确定性数值计算核验）；
  3. `DateDiff`（确定性日期跨度核验）。
- **门禁铁律**：
  1. **绝不猜正文**：严禁使用正则或关键词从自由文本中猜测声明或自动拼装断言；
  2. **绝不激进归一化**：引文核验严禁做激进标点替换或全半角归一化以“凑绿灯”；
  3. **绝不 fail-open**：任何未知、未注册、缺失或无法确定性求值的检查项必须诚实返回 `UNVERIFIED`，不得降级放行；
  4. **红灯硬阻断**：只要存在任意 `FAIL`，`MainGate` 无条件阻断落印合入；
  5. **TOCTOU 实时复核**：落印合入瞬间必须实时重算验真报告与工作树证据的 SHA-256 摘要，防止检查后至合入前的篡改漂移；
  6. **人类知情确认与防疲劳**：存在真实 `UNVERIFIED` 检查项时必须经人类显式知情确认方可落印；若提案包含 0 条可核验项（纯记录），诚实记录 `UNVERIFIED` 并在确认流中免打勾以防止确认疲劳；
  7. **观察域与验真域物理隔离**：附件、图像以及 MCP 外设返回的内容全部归属观察域，**永不直通 `PASS` 绿灯**。

### 不变量 IV：确认·留痕与会计三分法

- 每次事实落印均采用双父合入（`main` 当前头为第一父，已审阅提案提交为第二父），将人类拍板动作与草稿生成过程永久锚定在 Git DAG 中。
- 账本记录严格遵循会计三分法（`Posting-Kind`）：
  - `entry`：新增事实过账；
  - `estimate-change`：基于新信息对既有判断或估计的前瞻性变更；
  - `correction`：对历史已过账事实的红字冲正。
- **双时间轴投影**：业务发生时间（`Occurred-At`）与人类过账确认时间（`Confirmed-At`）严格分离，支持按“事件时间线”与“认知/过账时间线”独立投影。
- **红字冲正铁律**：`correction` 必须通过 `Corrects-Commit` 显式锚定 `main` 第一父链上的既有提交 OID，永久保留原始记录，绝不改写历史。

### 不变量 V：认知层极薄与外设只读隔离

- **Prompt Cache 静态前缀律**：System Prompt 与工具定义前缀在会话内保持字节级稳定，动态上下文仅追加在尾部。
- **摘要仅为派生视图**：阶梯压缩生成的摘要绝不替代原始事实；完整对话与工具轨迹必须落盘至仓外独立 JSONL 文件（类 `auditd`）。
- **只读 `subagent`**：子代理为类型级只读且严禁递归派生，无法修改账本或提案工作树。
- **`.claude-plugin` 只读挂载与写保护**：默认态下外部挂载插件目录对模型完全只读（内核工具集不包含任何插件写工具）；仅当宿主显式装配可选工具 `PluginAuthorTool` 时，允许创建与迭代更新 `.claude-plugin/plugin.json` 与 `skills/`，且 `write_file` 永远硬阻断写入 `sources/` 与 `.mcp.json`（外部真源仅可通过 `import_source` 逐字节导入 `sources/` 并校验 SHA-256，严防路径穿越与 `.mcp.json` 越界）。
- **MCP 观察总线**：由 `luoyin-runtime` 的 `mcp` feature 控制编译；支持插件级与工作区级 `.mcp.json`，内置 **`stdio`** 与 **`Streamable HTTP`** 两种标准 JSON-RPC 2.0 传输；主会话中所有 MCP 工具强制 `ToolAccess::ReadOnly` 且产出仅进入观察域；只读 `subagent` 仅保留显式声明 `readOnlyHint: true`（或配置 `"read_only": true`）的外部 MCP 工具。

---

## 4. 十年稳定落盘 ABI（原生 `git` 无损可读可验）

`luoyin-ledger` 的磁盘格式一次性定死，任何外部审计者在十年后无需运行 `luoyin` 二进制，仅凭标准 `git` 命令即可完整读取、追溯与核验全部账本事实。

### 4.1 核心实体与命名规范

- 统一中立实体名：**`ledger`**
- 标准类型与接口命名：`LedgerRepo`、`ledger_workspace`、`ledger_read`、`ledger_write`、`ledger_edit`、HTTP 路径前缀 `/api/ledgers/*`。

### 4.2 Git 仓库布局与配置键

| 位置 / 引用 | 规范值 | 语义说明 |
| :--- | :--- | :--- |
| `.git/config` | `ledger.id` | 账本全局稳定标识符 |
| `.git/config` | `ledger.lastKnownMain` | 本地已知的 `main` 最新提交 OID，用于单调防重写校验 |
| Git Notes 引用 | `refs/notes/verify` | 绑定在**提案分支 HEAD**（即 `main` 双父合入提交的第二父 `<merge_commit>^2`）上的确定性验真完整报告（JSON/结构化载体）；原生审计命令：`git notes --ref=verify show <merge_commit>^2` |
| 分支提案草稿目录 | `.git/proposals/` | Ring 3 分支提案元数据与草稿暂存目录（不污染工作树） |
| 默认 Commit Actor 邮箱 | `ledger@localhost` | 内核默认提交邮箱，允许上层调用方显式覆写 |

### 4.3 Commit Trailers 核心契约

所有合入 `main` 的落印提交必须在 Commit Message 尾部严格携带标准 Git Trailers（键值单行、UTF-8、冒号加单空格分隔）：

| Trailer 键 | 取值规范 | 约束与语义 |
| :--- | :--- | :--- |
| `Posting-Kind` | `entry` \| `estimate-change` \| `correction` | **必填**。会计三分法过账类型 |
| `Occurred-At` | RFC 3339 / ISO-8601 时间戳 | **必填**。业务事件实际发生时间 |
| `Corrects-Commit` | 40 位（或仓库哈希算法对应的完整）Git Commit OID | 当且仅当 `Posting-Kind: correction` 时**必填**；必须存在于 `main` 第一父链 |
| `Confirmed-By` | 非空单行标识字符串 | **必填**。执行落印拍板的人类确认者标识 |
| `Confirmed-At` | RFC 3339 / ISO-8601 时间戳 | **必填**。人类确认过账时间 |
| `Verified-Summary` | 单行确定性验真摘要 | **必填**。包含最终三灯结论与计数摘要 |
| `Verified-Report-Sha256` | 64 位小写十六进制 SHA-256 | **必填**。对应 `refs/notes/verify` 报告与 TOCTOU 复核锚定摘要 |
| `Session-Ref` | 单行会话引用标识 | **可选/按链路记录**。指向仓外 JSONL 完整轨迹的会话锚点 |
| `X-<Distro>-*` | 单行 UTF-8 文本 | **发行版扩展槽位**。允许下游发行版附加自定义元数据 |

#### `X-<Distro>-*` 扩展 Trailer 契约

- 键名必须匹配合法前缀 `X-<Distro>-<Field>`（ASCII 字母、数字与连字符，禁止空白与控制字符）；
- 值必须为合法单行文本（禁止 `\r`、`\n` 及 NUL 字节，防止 Trailer 注入）；
- 内核仅负责格式合规校验与原样 round-trip 序列化/反序列化落盘，**绝不解释其业务语义，也绝不允许其干扰双时间轴投影或核心不变量**。

---

## 5. Kernel 扩展槽位契约

为保持“机制在内核、策略在发行版”，`luoyin-ledger` 仅暴露以下两个极简、纯同步、强边界的内核槽位：

### 5.1 槽位一：可组合 `CheckEvaluator`

- **定位**：解开 `CheckSpec::Custom` 扩展点，使下游发行版能够在编译/装配期组合注册自定义确定性验真器（如特定行业计算器、结构化格式核验器）。
- **硬契约**：
  1. **纯同步与确定性**：必须在无 `tokio`、无网络、无 LLM 的纯同步上下文中执行；相同输入与源快照必须产出完全一致的判定结果；
  2. **未注册诚实降级**：对于未注册对应 evaluator 的 `CheckSpec::Custom`，内核必须诚实返回 `UNVERIFIED`（绝不 fail-open，绝不静默丢弃或视为 `PASS`）；
  3. **同等阻断效力**：自定义 `CheckEvaluator` 返回的 `FAIL` 与内置公理驱动（`VerifyQuote` / `Calc` / `DateDiff`）享有完全同等的红灯硬阻断效力，并完整计入 `refs/notes/verify` 与 `Verified-Report-Sha256`。

### 5.2 槽位二：LSM 风格 `GatePolicy` 钩子

- **定位**：在 `MainGate` 执行落印合入前的最后一道策略挂载点，参考 Linux Security Modules（LSM）的**只允许收紧（restrict-only）**语义。
- **默认实现**：`NoopPolicy`（内核默认不施加额外业务门槛，仅执行内核物理底线）。
- **硬契约**：
  1. **只允许收紧，永不可放宽**：`GatePolicy` 只能将内核本准备放行的提案改为拒绝（例如要求附加特定 `X-<Distro>-*` 签名字段、或要求满足团队级复核策略），**绝不能覆盖或绕过内核自身的硬拒绝**；
  2. **物理底线不可推翻**：无论 `GatePolicy` 如何实现，内核在调用 `GatePolicy` 之前及之后始终强制执行红灯硬阻断、TOCTOU SHA-256 复核、CAS 双父合入、单调防重写、以及 `Corrects-Commit` 第一父链校验；
  3. **纯同步与只读观察**：钩子只读取经内核核验后的只读上下文，严禁直接篡改 Git 仓库、提案内容或验真报告。
