# GeneHub 全栈状态同步统一简化落地执行计划

- **状态**：执行中（已纳入最新主干同步前置步与 5 类门禁/测试工程改造清单）
- **日期**：2026-12-01
- **执行槽位**：`spaces/dev-3`
  - Open 仓：`worktrees/dev-3/genethub`（分支当前在 `96b3517c`；远端最新主干 `origin/main` 已前进 5 个 PR `#95`–`#100` 至 `28e79c0ed099cbac17bf3b0f1a54f90a8c9417c2`，`lines.product = 194,433` 行，实际三方合并有 16 个未自动解决的文件）
  - Cloud 仓：`worktrees/dev-3/genethub-cloud`（分支 `2b5ac51995d8a9d4f363312be1b50f0f6c93f5b1`，已包含远端最新主干 `origin/main` `5b4b06a5`，`0` 落后）
- **配套技术提案**：[sync-full-stack-simplification-proposal-20261201.md](./sync-full-stack-simplification-proposal-20261201.md)

---

## 一、为什么要彻底换掉 `dev-3` 之前的推进方式

对 `worktrees/dev-3/genethub` 近期提交历史与门禁脚本做源码级复盘后，前期“连续几天都在改皮毛、演进极慢”的原因非常明确：

1. **微提交循环把 90% 以上时间消耗在门禁仪式而非架构简化**
   - `dev-3` 最近 25 次提交（`7ee00855..68fa817f`）单次改动几乎全部只有 `6~60` 行（如 `68fa817f` `+24/-28`、`b5685fc8` `+10/-14`、`7bee8824` `+6/-9`、`26598770` `+3/-7`）。
   - 每改几十行就跑一轮完整测试套件、`sync-simplicity-gate.py ratchet` 和 `reviewctl` 审查封印，不仅把时间耗尽在测试启动与流程上，还迫使修改只能停留在单个函数内部抠几行字面量，根本动不了跨模块的平行状态机。
2. **`sync-simplicity-gate.py` 把过渡期双轨实现写死成了正则枷锁**
   - **中间态函数名死锁**：`scripts/sync-simplicity-gate.py` 的 `ownership_report`（第 `517–958` 行）用大段正则硬编码了过渡期的双轨函数名与局部变量结构——例如强制要求 `router/views.rs` 保留 `SessionHistoryQuery::Window` 与 `history_snapshot`、要求 `protocol/client.ts` 保留 `openLive`/`readTimeline`/`fillGap`、要求 `session/store.rs` 保留 `read_catalog`/`confirmed_window`、要求 `dataplane/sync.rs` 保持单个 `Option<Projection>`（`source.0.dependent`）。只要整块删掉旧层，这些绑死旧名字的正则就报错。
   - **单族逐提交死棘轮**：`docs/proposals/sync-simplicity-budget.json` 把 `daemon-sync`（`4,788`）、`protocol`（`5,998`）、`protocol.entryPoints`（`91`）锁死在当前精确值；如果每次只改一两个文件，连 `+70` 行的通用薄端口都加不进去，只有**在同一工作树一次性打通上下游并整块删掉数千行消费端旧代码**，分族与总账才会同时大幅下降。
3. **现有工作流制度完全支持大步重构**
   - `genethub-role-development` 与 `genethub-modify-review` 只要求在形成**重大进展提交**前跑通受影响测试并执行 `reviewctl` 封印（`reviewctl` 会自动按 `<= 12 文件 / 64 KiB` 分批），**从不要求在工作树重构中途每改几十行就跑测或提交**。

---

## 二、核心执行纪律：前置对齐新主干 + 四阶段「门禁改齐 → 大步重构 → 基线对比收敛 → 集中验证封印」

全栈简化在大动代码前先完成**前置阶段 0（对齐最新 `origin/main`）**与**阶段 1（5 类门禁与测试工程全面改齐）**，随后压缩为 **2 个万行级大步里程碑**推进，彻底取消几十行的碎步提交：

### 前置阶段 0：先对齐最新主干 `origin/main`（`28e79c0e`），解决冲突后再开工

- **双仓主干差异核查结果**：
  - `genethub-cloud`：`dev-3`（`2b5ac519`）已包含最新 `origin/main`（`5b4b06a5`），`0` 落后，无须合并冲突。
  - `genethub`：`origin/main` 自上次合并点 `1fc916f7` 前进了 **5 个 PR（`#95`、`#96`、`#97`、`#98`、`#100` -> `28e79c0ed099cbac17bf3b0f1a54f90a8c9417c2`，+1,786 / -420 行，`lines.product = 194,433`）**，恰好集中改动了独立预览、批注、会话可靠性与路由文件，约 30 个文件同时有改动，实际三方合并产生 **16 个未自动解决的文件**（包括 `file_access.rs`、`hooks/mod.rs`、`preview_feedback.rs`、`router.rs`、`session/store.rs`、`AssetPreviewPage.tsx`、`IndependentPreview*.tsx` 与 `Preview*.tsx`）。
- **防踩坑对齐策略（禁止逐提交回放 643 个历史提交）**：
  - `dev-3` 相对 `1fc916f7` 已有 643 个提交且包含历史合并节点（如 `9c0a0cde`）。直接运行逐提交 `git rebase origin/main` 会把早已被后续提交覆盖的过渡代码重复解冲突数十次，且改写历史基线 SHA 会破坏 GitHub CI 的 `sync-simplicity-gate.py check --verify-adopted`。
  - **标准做法**：先用 `git stash` 暂存工作树未提交初稿，沿用 `9c0a0cde` 先例执行**一次三方合并 `git merge origin/main`**（或单次树级对齐），**只解 1 次当前顶端与 `28e79c0e` 的冲突**——完整保留主干 `#95`–`#100` 的独立预览同源 frame、启动耗时、返回保活、面板入口修复，同时保留 `dev-3` 的 `sync/call` 内核成果；编译与基础契约测试通过后连同下方门禁调整一起提交并推送到 `origin/dev-3`，以此最新干净 SHA 作为后续两大步重构的对照基线。

### 阶段 1：5 类门禁与测试工程一次性改齐（解除旧假设与效率干扰）

新提案涉及 7 大同步平面重构与 `origin/main` 新功能合入，现有仓库中有 **5 类门禁/测试工程约束**如果不提前改齐，会在中途或 CI 直接误杀大步落地，必须在阶段 1 一次性改到位：

| 门禁 / 测试工程模块 | 旧约束对新提案的干扰点 | 具体改造方案 |
|---|---|---|
| **1. 同步简化门禁与账本**<br>`scripts/sync-kernel-ledger.py`<br>`scripts/sync-simplicity-gate.py`（+ `.test.py`）<br>`docs/proposals/sync-simplicity-budget.json` | ① `MAIN` 写死旧 `1fc916f7`（`193,475` 行），合入新主干 `28e79c0e`（`194,433` 行）后 `validate_budget`/`validate_ratchet` 立即报错；<br>② `protocol.entryPoints <= 91` / `callNames <= 54` 死上限逆向惩罚“把 `preview.feedback` 1,281 行单入口多动作隧道拆成诚实的声明式视图”；<br>③ `ownership_report`（`517–958` 行）硬编码 `history_snapshot`/`openLive`/`read_catalog`/`source.0.dependent` 等过渡函数名；<br>④ `FINAL_PHASE_DIGEST` 绑死已作废的 24h 计划 `sync-final-phase-budget.json`。 | ① 将 `MAIN` 重锚定至最新主干 `28e79c0ed099cbac17bf3b0f1a54f90a8c9417c2`，解除逐提交单族死棘轮，只在里程碑节点校验相对新主干大幅净减（同时保留 `--verify-adopted` 对历史 `ADOPTED` 节点的只读测量兼容）；<br>② 取消 `entryPoints`/`callNames` 僵化数字封顶，改为静态禁止隧道式 `Get/Open/List` 伪动作；<br>③ 删除 `ownership_report` 过渡函数名正则与 `FINAL_PHASE_DIGEST` 死锁；<br>④ 将纯测试桩 `fake-socket.ts`（`476` 行）归入测试辅助目录并等额扣减预算基线。 |
| **2. CI 协议契约门禁**<br>`scripts/ci-sync-contract.mjs`（+ `.test.mjs`） | 第 `96–98` 行用 `router.indexOf("features: Some(")` + `indexOf(".collect()")` 硬截取字符串，M01 化简 `router.rs` 时会直接抛异常炸断 GitHub CI `changes` 任务。 | 改为稳健语法提取或直接读取协议特性常量表；同时在大步一/二退役旧隧道动作（如 `preview.feedback` 旧隧道变体、`provider.operation` `Get`）时同步写入防回潮列表。 |
| **3. 整案完成度门禁**<br>`scripts/sync-kernel-completion.mjs`（+ `.test.mjs`）<br>`docs/proposals/sync-kernel-acceptance.json` | 硬编码旧 v9 练习题的 14 文件白名单（`auditGuideFiles`）及测旧 `PageCatalog`/`activity-pages` 内部实现的 `requiredOwnershipCases`。 | 更新 `sync-kernel-acceptance.json` 与 `.test.mjs`，对齐本次全栈 7 大同步平面终态验收准则，移除旧内部白名单绑定。 |
| **4. `testing/` 测试工程与律法门禁**<br>`testing/framework/drivers/client.ts`<br>`testing/{journeys,specialties}/**`<br>`testctl lint` / `testctl governance check` | ① `drivers/client.ts` 的 `openTimeline` 依赖旧双轨 `TimelineSnapshot`，`testing/{journeys,specialties}` 约 **30 个文件、220+ 处**直接调旧 `readScope("session.history", { recentRounds, beforeItemId })`、`layer: "narrative"` 与 `act("preview.feedback", { operation })`；<br>② `testctl governance check` 机械强检 `L03`（禁跨层互引）、`L04`（禁逆向引基建）、`L16`（禁引 `packages/workbench/src/**`）；`L11` 约束测试提交边界；`test_retention` 拦截无声明删单测。 | ① 大步一删双轨与预览隧道时，统一在 `testing/framework/drivers/client.ts`（仅通过公开 `@genehub/workbench/client` 与 `@genehub/proto`，严守 `L16`）封装单轨 `round.trunk.*` + `session.summary` + `live` 辅助，一次性批量更新 ~30 个 journey/specialty 用例；<br>② 收敛期用秒级 `npm --prefix testing run testctl -- lint` 与 `governance check` 校验零违规（注：`rust-parity.json` 中 86 条已 `retired`，无活跃 `deprecated/rust` Cargo 套件阻断 `L13`）；<br>③ 随旧内部模块退出的 `.rs`/`.test.ts` 就近单测在提交信息写明 `Test-Replaced: <old> -> <new>`；若按 `L11` 严格分提，将 `testing/` 适配紧随产品提交单独成提。 |
| **5. 跨包与双仓隐性 CI 门禁**<br>`.github/workflows/ci.yml`（Open & Cloud） | ① Open CI `changes` 必跑 `scripts/script-agent-usage.test.py`；桌面端测试含 `apps/desktop/src-tauri/tests/{wiring,supervision}.rs`；<br>② Cloud CI 通过 `git ls-remote origin refs/heads/dev-3` 强制拉取同名 Open 远端分支联调构建。 | ① 大步二改 Python SDK 时保持 `genehub_agent.usage` 兼容并通过 `script-agent-usage.test.py`，改 `host`/`cli`/`desktop` 时同步编译 `--workspace` 含桌面测试目标；<br>② 任何跨仓变更坚持**先 push Open `dev-3`、再推/验 Cloud `dev-3`**。 |

> **必须 100% 保留的真契约底线**：① 公开 CLI `schema` 基线（`d3ac1303` / `published_cli_schemas_preserve_baseline`）零破坏；② 已退役旧协议帧与禁用符号零回潮；③ `dataplane/` 内零业务特例词汇且外部模块 `daemon.stateBroadcasts == 0`、`daemon.cursorCodecs == 0`、`workbench.stateTimers == 0`；④ 各代码族与总行数相对新主干 `28e79c0e`（`194,433` 行）大幅净减。

### 阶段 2：面向终态整块重构（重构期 —— 只跑秒级编译/类型检查，零重测、零微提交）

- **直接写终态、直接整块删旧层**：在同一工作树内先把通用薄端口写到位，紧接着**直接删除平行旧文件、旧状态缓存与旧双轨分支**，绝不写“新旧共存兼容胶水”。
- **只用编译器报错驱动全链路切齐**：重构期间只允许运行秒级类型与编译检查命令：
  ```bash
  # Open 仓快速编译导航
  cargo check --manifest-path worktrees/dev-3/genethub/Cargo.toml --workspace
  npm --prefix worktrees/dev-3/genethub/packages/workbench run build

  # 涉及 Cloud 仓时追加快速类型检查
  npm --prefix worktrees/dev-3/genethub-cloud/server run typecheck
  npm --prefix worktrees/dev-3/genethub-cloud/console run typecheck
  ```
- **重构期三不准**：在整步范围内所有模块切齐、上述编译与类型检查全部归零前，**不准跑 `testctl`、不准跑全量 `cargo test`、不准中途暂存提交**。

### 阶段 3：对照基线 SHA 四维对比收敛（收敛期 —— 防止大改漏掉边界语义）

代码大幅删改并编译全绿后，**先不盲跑重测**，必须拿当前工作树与干净基线 SHA（Open 采用本次主干对齐与门禁调整提交，Cloud 为 `2b5ac519`）逐项完成以下 **4 张收敛对账单**：

1. **保护语义对账单（遍历 `git diff <base>` 删除区逐项勾对）**
   旧代码虽然臃肿，但往往在手写胶水里夹带了真实的边界保护。必须逐模块检查以下 7 类保护语义是否已在统一内核单点接住：
   - **条件并发写（`ifToken` CAS）**：元数据编辑、草稿编辑、文件预览批注在版本不匹配时是否稳定返回冲突错误且不覆盖落盘；
   - **断线重试幂等（`opId` + 参数摘要）**：收件箱投递、会话创建、Provider 配置、文件传输在重连重发同一 `opId` 时是否命中回执而不重复执行副作用；
   - **坏文件保留与墓碑（`retain` + tombstone）**：磁盘 JSON/JSONL 半写或损坏时，`FileTableAdapter` 是否保持原条目可读/不被当作删除清空；真实删除是否发出 `Remove` 墓碑使 `--since` 增量消费端准确移除；
   - **源切换与撤权清空**：机器切换、daemon 实例重启（`daemonInstanceId` 变化）、设备撤权或分享过期时，`ScopeCache` 与活跃流代际围栏是否原子丢弃旧数据、绝不跨源串台；
   - **子进程生命周期**：Agent 或 Preview/Speech/Capture 子进程崩溃退出时，宿主是否清理瞬态流、保留已确认持久节点与待决用户请求，并按退避策略恢复；
   - **游标边界**：跨机游标、越界游标是否统一触发 `reset = true` 重置或明确拒绝；
   - **权限边界**：完整认证连接（等价目标 OS 账户权限）与 `PreviewShare` 只读/可评分享的范围隔离是否严密，Cloud Hub 上报是否保持零本机绝对路径泄漏。
2. **外部兼容对账单**
   - 运行单条秒级 CLI schema 校验测试：
     ```bash
     cargo test --manifest-path worktrees/dev-3/genethub/Cargo.toml -p genet-daemon --lib cli_front::query::tests::published_cli_schemas_preserve_baseline -- --exact
     ```
   - 核对 `.genethub/` 既有会话 JSONL、轮次 `t-0000.jsonl`、`.code-workspace` 样本读取零格式破坏。
3. **规模与纯度对账单**
   - 运行 `python3 scripts/sync-kernel-ledger.py` 与 `node scripts/ci-sync-contract.mjs`，对照提案模块表核实净减幅度（确认是真正删掉了平行机制，而非把代码挪到别的目录）。
4. **单测迁移对账单**
   - 对随旧内部结构（如 `PageCatalog`、`Snapshot`、`confirmNarrative`、`preview_feedback` 隧道）一并删除的旧内部单测，核对相应业务行为是否已由统一端口/端到端契约测试覆盖，并整理好提交说明所需的 `Test-Replaced: <old> -> <new>` 清单。

### 阶段 4：一次性集中验证与受控封印提交（交付期 —— 每大步只付一次门禁成本）

四维对比收敛全部勾对完毕后，集中执行一次完整机械验证与受控提交：
1. 集中运行本步受影响领域的 `cargo test`、`workbench test`（涉及 Cloud 则跑 `server`/`console` 测试）及必要的 `testctl` 关键回归；
2. 集中修复测试暴露的边界问题（修完复核对应编译与失败项，不扩写无关代码）；
3. 运行 暂存整步完整候选并运行 `python3 scripts/sync-simplicity-gate.py check --milestone --rev INDEX --message-file <msg>` 确认 `ok: true`；
4. 执行一次 `reviewctl.py open -> answer -> commit` 产出该里程碑的重大进展提交。

---

## 三、两大步里程碑详细作战清单

> 默认按「**大步一（本机核心与全端并轨）→ 大步二（产生端/子进程管道统一与端云团队贯通）**」推进；若你希望优先解决 `执行产生端 ↔ Daemon`，大步二的 P1A/P1B 独立性极强，可直接调到第一步执行。

### 大步一：本机内核薄端口 + 磁盘源 + 内部多维派生 + 全端客户端一次性并轨
- **覆盖范围**：平面 `P2 + P3 + P4`（模块 `M01 + M04 + M05 + M06 + M07 + M08 + M09`，单仓 `genethub` 内闭环）
- **预计规模变化**：单步预计净减 **`-14,500 ~ -19,200` 行**（以本次主干对齐提交的实测值为起点，必须低于 `174,969` 总上限与全部 5 个代码族上限）

#### 1. 具体删改动作清单
1. **内核薄端口落位与路由去胶水（M01）**
   - 在 `apps/daemon/src/dataplane/` 落地 `FileTableAdapter<K, V>`（~140 行）、泛型分页游标 `PageScope<Q, A>`、多下游 `Projection` 切片级联与通用 `(op_id, args_digest)` 回执辅助；
   - 将 `FileTree`、`Git`、`Processes`、`SessionWatch` 统一收敛为标准按需观察源；
   - 删除 `router.rs` + `router/views.rs` 中仅做二次拆装与 `SessionHistoryQuery::{Window, Layer}` 双轨分流的中转包装，清理 `packages/proto/src/` 中退役的旧快照、专用页与隧道请求枚举。
2. **磁盘事实源全面并入 `FileTableAdapter`（M04）**
   - `session/store.rs`（`4,516` 行）：整块删除约 `1,800` 行的 `PageCatalog` 内存窗口、`confirmed_window`/`metadata_window`/`catalog_changes`、`publish_catalog` 及 `creation_intent` 锁表，纯化为 `.genethub` 物理格式读写器；
   - `workspace.rs`（`2,301` 行）：删除多套重复快照编码（`summary_objects_versioned`/`summary_snapshot`/`catalog_after`），只保留单一 `ObjectView<WorkspaceId, _, WorkspaceRecord>`；
   - `hooks/*`、`config.rs`、`access.rs`、`devices.rs`、`agent_space.rs`、`file_access.rs`：删除各自手写的指纹扫描、`.lock` 文件与多处手动失效调用，统一挂接 `FileTableAdapter`。
3. **Daemon 内部单轨历史与声明式多维派生（M05）**
   - `session/manager.rs`（`7,362` 行）+ `rounds.rs`（`836` 行）：彻底删除 `history_snapshot` 整包叙事组装路径，封存历史唯一走 `RoundSummary` + `RoundTrunk` 节点，`live` 仅推活跃轮增量；
   - 目录、分页、项目计数、概览、协调摘要与 `agent_routing.rs` 全部改为从基础 `ObjectView` 经多下游 `Projection` 自动级联派生，删除手工扇出；
   - `inbox.rs`、`provider_control.rs`（移除 `Get` 伪动作）、`artifacts.rs` 全部收敛为对应 `Projection` 下以 `opId` 为键的普通状态对象。
4. **Workbench 主壳、面板、Preview 全栈与 CLI 彻底去第二缓存（M06 + M07 + M08 + M09）**
   - **M06 Workbench 核心**：删除 `confirmNarrative`、`readEarlierHistory`、`client.ts` 中的 `openLive`/`readTimeline`/`fillGap` 私有历史拉取及 `localConversation.ts` 回执账本；`TimelineView.tsx` 直接通过 `useScope` 读 `RoundTrunk` + `live` `ScopeCell`；`session/store.ts`（`2,155` 行）砍至 `< 750` 行纯界面态；`workspace/directory.ts` 退为每源 `ScopeCache` 上的纯选择器；合并 `scope-cache.ts` 点读与订阅重复安装管线。
   - **M07 业务面板与语音前端**：`speech/useSpeechInput.ts`、`ProviderManager.tsx` 等全部改为 `useScope` 订阅对应视图，删除前端自管轮询状态机与所有写后手动 `refresh()`。
   - **M08 Preview 全栈与沙箱桥**：废除 `preview_feedback.rs` + `fileFeedback.ts` 在单个 `act("preview.feedback")` 内隧道化手写的 `open/draft/upsert/remove` CRUD，改为标准 `native_sync_views!` + `ifToken` 动作；`preview/storage.ts` 的 iframe `postMessage` `localStorage` 桥直接收发 `SyncBatch (Put/Remove/reset)`；`AssetPreviewPage.tsx` 与 `service_preview.rs` 运行态/pin 状态统一走 `useScope`。
   - **M09 CLI 前端**：删除 `cli_front/{generic,query,rpc}.rs` 中的 CLI 专属分页重试循环与双份命令表，删除 `file.rs` 私有传输回执表，全部收敛为声明式别名行与标准 `sync` 消费。

#### 2. 大步一集中收敛验收标准
- `cargo check --workspace` 与 `workbench build` 零错误；
- 主干对齐后的新基线四维对比收敛单全部勾对通过；
- 集中跑通：`cargo test --workspace`、`npm --prefix packages/workbench test`、`node scripts/ci-sync-contract.mjs`、`python3 scripts/sync-simplicity-gate.py check --rev INDEX`；
- 关键场景实测通过：3 万会话冷热恢复与 `--since` 增量/墓碑同步、流式生成中途断线重连零缺口零重复、并发 `ifToken` 冲突拒绝、同 `opId` 断线重试幂等、主工作台/独立预览页/分享页三端批注实时一致、H5 `localStorage` 持久化、撤权原子清缓存。

---

### 大步二：产生端/子进程 `StdioSyncBridge` 统一 + Cloud 端云贯通 + 团队看板简化
- **覆盖范围**：平面 `P1A + P1B + P5 + P6`（模块 `M02 + M03 + M10 + M11`，跨 `genethub` 与 `genethub-cloud` 双仓）
- **预计规模变化**：单步预计再净减 **`-6,100 ~ -8,700` 行**（其中 Open 再净减 `-5,250 ~ -7,400` 行，最终落至 **`156,570 ~ 163,390` 行**；Cloud 净减 `-850 ~ -1,310` 行，落至 **`13,968 ~ 14,428` 行**）

#### 1. 具体删改动作清单
1. **`StdioSyncBridge` 与 Python SDK 统一底座（M01 管道端口 + M02 SDK）**
   - 在 `dataplane/` 补齐约 `70` 行的 `StdioSyncBridge`（在 `AsyncRead + AsyncWrite` 管道上收发标准 `SyncBatch` / `Call` / `Live` JSON 帧）；
   - 在 `apps/daemon/builtin-agents/sdk/genehub_agent/` 提供对应轻量 `SyncBatch/Live` 发射器与统一的流式 Turn/Item 状态折叠器。
2. **Agent 产生端双栈合并与外部包装器去重（M02 — P1A）**
   - 内置 Rust `apps/agent` 与 Python `serve.py` 统一走 `StdioSyncBridge`：握手首包即推 `SyncBatch(reset=true)`（能力、模型目录、待决 `AgentUserRequest`、已确认轮次项），活跃吐字走 `Live`，并从父进程只读接收已授权 `ProviderConfig` `SyncBatch`；
   - 合并 `adapter/genet.rs`（`1,413` 行）与 `adapter/script/host.rs`（`1,865` 行）的状态接纳器，直接写入 `RegistryProjection` 与会话 `ObjectRows`，**整块删除** `Snapshot`/`ScriptState`/`SessionLink` 中间态、`script/pending.rs` 独立落盘及 `script/providers.rs` 反向查询；
   - `claude_family/replay.py`、`cursor_print.py`、`codex/agent.py`、`codex_translate.py` 统一复用 SDK 流折叠器，只保留各 CLI 专属输出词法解析。
3. **本机工作子进程与宿管控制面统一（M03 — P1B）**
   - `preview_data.rs` + `static_preview.rs`：删除私有 stdin `register_view`/`revoke_view` 命令流与 `Views` 副本，改由 `StdioSyncBridge` 同步活跃 `PreviewGrant` 表；
   - `daemon/src/speech/*`：探测缓存、识别阶段状态与用户选词回执并入 `Projection` + `FileTableAdapter`，删除 `speech/feedback.rs`（`667` 行）独立回执存储层；
   - `apps/capture/src/state.rs` 与 `host`/`cli`/`desktop` 升级状态：统一到共享状态对象 schema 与原子状态表，删除跨四进程的重复状态拼装与轮询胶水。
4. **Daemon ↔ Cloud Hub ↔ Console 端云贯通与团队看板简化（M10 + M11 — P5 / P6）**
   - `daemon/src/hub.rs` + Cloud `server/src/http/workspace-catalog.ts` + `machine-directory.ts`：工作区名册上报与 Hub→Console SSE 统一切换为 `SyncBatch { version, baseVersion, reset, ops }`（严格保留 Bearer 鉴权、配额与零本机路径隐私边界）；
   - Cloud `console/src/`：复用 `@genehub/workbench` 的 `ScopeCache` / `applySyncPart` 接纳 SSE 增量，删除收到空 `"changed"` 后的全量 REST 重拉与 `.then(onRefresh)`；`diagnostics.ts`（`1,542` 行）统一切换为读取单轨 `round.trunk` 节点；
   - `builtin-skills/genehub/board.py`（`1,182` 行）：整块删除用 Python 标准库手写的 RFC 6455 WebSocket 服务端与定时轮询，改由 `genet sync --watch` 增量流配合原生 Preview 呈现；`team.py` / `tasks.py` 切结构化状态与 `--since` 游标对账，删除错误文案匹配。

#### 2. 大步二集中收敛验收标准
- Open 与 Cloud 双仓编译、类型检查与构建零错误；
- 双仓基线对比收敛单（含零本机路径泄漏审计）全部勾对通过；
- 集中跑通：Open `cargo test --workspace` + `workbench test`、Cloud `server test` + `console test` + `console build`、`sync-simplicity-gate.py complete`；
- 关键场景实测通过：内置 `genet` Agent 与全部脚本 Agent（Claude/Codex/Cursor/CodeBuddy）冷启动即就绪、子进程强杀重启自动恢复会话与待决审批卡、Preview TLS Worker 授权实时吊销、语音识别与选词回执闭环、Workbench 与 Cloud Console 配对/改名/撤权/离线秒级一致、1+N 团队派单与实时看板更新通过。

---

## 四、防失控护栏（大改不乱的硬约束）

1. **基线锚点不动**：工作树大改期间绝不重写或污染基线 `HEAD`，随时可用 `git diff HEAD -- <path>` 对照改前行为细节；若单步内同时改动 Rust 与 TS 跨度过大，允许在同一工作树内按「先让 `cargo check --workspace` 全绿 → 再让 `workbench/cloud typecheck` 全绿」分两段推进编译检查点，但中间仍不跑重测、不提交半成品。
2. **禁止新建兼容双轨**：遇到旧调用点一律直接改到终态签名或直接删除，禁止为了少改几个文件而保留 `legacy_*` / `*_v1` 旁路。
3. **跨仓契约同步验证**：大步二修改 Daemon↔Cloud Hub 协议时，必须在同一轮联调跑通双仓真实收发测试，再分别在两仓执行 `reviewctl` 成对封印提交。

---

## 五、开工前确认项

1. **两大步执行顺序**：按默认顺序先执行 **大步一（本机核心与全端并轨）** 再执行 **大步二（产生端/子进程与端云贯通）**，还是将 **产生端/子进程 `StdioSyncBridge` 统一（M02 + M03）** 提到第一步优先执行？
2. **Cloud `workspace-catalog` 兼容窗口**：大步二切换 Daemon↔Cloud 名册同步为 `SyncBatch` 时，是否为旧版桌面端保留一个 Beta 周期的双格式接收兼容，还是随新版本一次性切齐？
