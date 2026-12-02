# GeneHub 全栈状态同步统一简化落地执行计划

- **状态**：终态集中验证与封印收官中（全栈四大战役代码重构与 2026-12-02 里程碑预算校准已全部达标，`MILESTONE_ALL_GREEN: True`）
- **日期**：2026-12-01（2026-12-03 主干校准）
- **执行槽位**：`spaces/dev-3`
  - Open 仓：`worktrees/dev-3/genethub`（2026-12-02 阶段已合入主干 `28e79c0ed099cbac17bf3b0f1a54f90a8c9417c2` `lines.product = 194,433` 行；当时工作树实测 `lines.product = 175,379` 行，真实净减 `-19,054` 行，全部 14 项 `ZERO_TARGETS == 0` 与五族里程碑上限均已达标）
  - Cloud 仓：`worktrees/dev-3/genethub-cloud`（分支 `cc6389f`，已完成 `SyncBatch` 增量名册改造并推送 `origin/dev-3`）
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

### 2026-12-01 前置阶段 0：先对齐当时的主干 `origin/main`（`28e79c0e`），解决冲突后再开工

- **双仓主干差异核查结果**：
  - `genethub-cloud`：`dev-3`（`2b5ac519`）已包含最新 `origin/main`（`5b4b06a5`），`0` 落后，无须合并冲突。
  - `genethub`：`origin/main` 自上次合并点 `1fc916f7` 前进了 **5 个 PR（`#95`、`#96`、`#97`、`#98`、`#100` -> `28e79c0ed099cbac17bf3b0f1a54f90a8c9417c2`，+1,786 / -420 行，`lines.product = 194,433`）**，恰好集中改动了独立预览、批注、会话可靠性与路由文件，与 `dev-3` 存在 **30 个三方冲突文件**（`file_access.rs`、`hooks/mod.rs`、`preview_feedback.rs`、`router.rs`、`session/{manager,preview_review,store}.rs`、`space_descriptor.rs`、`workspace.rs`、`domain.rs`、`AssetPreviewPage.tsx`、`IndependentPreview*.tsx`、`Preview*.tsx`、`session/store.ts` 等）。
- **防踩坑对齐策略（禁止逐提交回放 643 个历史提交）**：
  - `dev-3` 相对 `1fc916f7` 已有 643 个提交且包含历史合并节点（如 `9c0a0cde`）。直接运行逐提交 `git rebase origin/main` 会把早已被后续提交覆盖的过渡代码重复解冲突数十次，且改写历史基线 SHA 会破坏 GitHub CI 的 `sync-simplicity-gate.py check --verify-adopted`。
  - **标准做法**：先用 `git stash` 暂存工作树未提交初稿，沿用 `9c0a0cde` 先例执行**一次三方合并 `git merge origin/main`**（或单次树级对齐），**只解 1 次当前顶端与 `28e79c0e` 的 30 个文件冲突**——完整保留主干 `#95`–`#100` 的独立预览同源 frame、启动耗时、返回保活、面板入口修复，同时保留 `dev-3` 的 `sync/call` 内核成果；编译与基础契约测试通过后连同下方门禁调整一起提交并推送到 `origin/dev-3`，以此最新干净 SHA 作为后续两大步重构的对照基线。

### 阶段 1：5 类门禁与测试工程一次性改齐（解除旧假设与效率干扰）

新提案涉及 7 大同步平面重构与 `origin/main` 新功能合入，现有仓库中有 **5 类门禁/测试工程约束**如果不提前改齐，会在中途或 CI 直接误杀大步落地，必须在阶段 1 一次性改到位：

| 门禁 / 测试工程模块 | 旧约束对新提案的干扰点 | 具体改造方案 |
|---|---|---|
| **1. 同步简化门禁与账本**<br>`scripts/sync-kernel-ledger.py`<br>`scripts/sync-simplicity-gate.py`（+ `.test.py`）<br>`docs/proposals/sync-simplicity-budget.json` | ① `MAIN` 写死旧 `1fc916f7`（`193,475` 行），合入新主干 `28e79c0e`（`194,433` 行）后 `validate_budget`/`validate_ratchet` 立即报错；<br>② `protocol.entryPoints <= 91` / `callNames <= 54` 死上限逆向惩罚“把 `preview.feedback` 1,281 行单入口多动作隧道拆成诚实的声明式视图”；<br>③ `ownership_report`（`517–958` 行）硬编码 `history_snapshot`/`openLive`/`read_catalog`/`source.0.dependent` 等过渡函数名；<br>④ `FINAL_PHASE_DIGEST` 绑死已作废的 24h 计划 `sync-final-phase-budget.json`。 | ① 当期将 `MAIN` 重锚定至主干 `28e79c0ed099cbac17bf3b0f1a54f90a8c9417c2`，解除逐提交单族死棘轮，只在里程碑节点校验相对新主干大幅净减（同时保留 `--verify-adopted` 对历史 `ADOPTED` 节点的只读测量兼容）；<br>② 取消 `entryPoints`/`callNames` 僵化数字封顶，改为静态禁止隧道式 `Get/Open/List` 伪动作；<br>③ 删除 `ownership_report` 过渡函数名正则与 `FINAL_PHASE_DIGEST` 死锁；<br>④ 将纯测试桩 `fake-socket.ts`（`476` 行）归入测试辅助目录并等额扣减预算基线。 |
| **2. CI 协议契约门禁**<br>`scripts/ci-sync-contract.mjs`（+ `.test.mjs`） | 第 `96–98` 行用 `router.indexOf("features: Some(")` + `indexOf(".collect()")` 硬截取字符串，M01 化简 `router.rs` 时会直接抛异常炸断 GitHub CI `changes` 任务。 | 改为稳健语法提取或直接读取协议特性常量表；同时在大步一/二退役旧隧道动作（如 `preview.feedback` 旧隧道变体、`provider.operation` `Get`）时同步写入防回潮列表。 |
| **3. 整案完成度门禁**<br>`scripts/sync-kernel-completion.mjs`（+ `.test.mjs`）<br>`docs/proposals/sync-kernel-acceptance.json` | 硬编码旧 v9 练习题的 14 文件白名单（`auditGuideFiles`）及测旧 `PageCatalog`/`activity-pages` 内部实现的 `requiredOwnershipCases`。 | 更新 `sync-kernel-acceptance.json` 与 `.test.mjs`，对齐本次全栈 7 大同步平面终态验收准则，移除旧内部白名单绑定。 |
| **4. `testing/` 测试工程与律法门禁**<br>`testing/framework/drivers/client.ts`<br>`testing/{journeys,specialties}/**`<br>`testctl lint` / `testctl governance check` | ① `drivers/client.ts` 的 `openTimeline` 依赖旧双轨 `TimelineSnapshot`，`testing/{journeys,specialties}` 约 **30 个文件、220+ 处**直接调旧 `readScope("session.history", { recentRounds, beforeItemId })`、`layer: "narrative"` 与 `act("preview.feedback", { operation })`；<br>② `testctl governance check` 机械强检 `L03`（禁跨层互引）、`L04`（禁逆向引基建）、`L16`（禁引 `packages/workbench/src/**`）；`L11` 约束测试提交边界；`test_retention` 拦截无声明删单测。 | ① 大步一删双轨与预览隧道时，统一在 `testing/framework/drivers/client.ts`（仅通过公开 `@genehub/workbench/client` 与 `@genehub/proto`，严守 `L16`）封装单轨 `round.trunk.*` + `session.summary` + `live` 辅助，一次性批量更新 ~30 个 journey/specialty 用例；<br>② 收敛期用秒级 `npm --prefix testing run testctl -- lint` 与 `governance check` 校验零违规（注：`rust-parity.json` 中 86 条已 `retired`，无活跃 `deprecated/rust` Cargo 套件阻断 `L13`）；<br>③ 随旧内部模块退出的 `.rs`/`.test.ts` 就近单测在提交信息写明 `Test-Replaced: <old> -> <new>`；若按 `L11` 严格分提，将 `testing/` 适配紧随产品提交单独成提。 |
| **5. 跨包与双仓隐性 CI 门禁**<br>`.github/workflows/ci.yml`（Open & Cloud） | ① Open CI `changes` 必跑 `scripts/script-agent-usage.test.py`；桌面端测试含 `apps/desktop/src-tauri/tests/{wiring,supervision}.rs`；<br>② Cloud CI 通过 `git ls-remote origin refs/heads/dev-3` 强制拉取同名 Open 远端分支联调构建。 | ① 大步二改 Python SDK 时保持 `genehub_agent.usage` 兼容并通过 `script-agent-usage.test.py`，改 `host`/`cli`/`desktop` 时同步编译 `--workspace` 含桌面测试目标；<br>② 任何跨仓变更坚持**先 push Open `dev-3`、再推/验 Cloud `dev-3`**。 |

> **必须 100% 保留的真契约底线**：① 公开 CLI `schema` 基线（`d3ac1303` / `published_cli_schemas_preserve_baseline`）零破坏；② 已退役旧协议帧与禁用符号零回潮；③ `dataplane/` 内零业务特例词汇且外部模块 `daemon.stateBroadcasts == 0`、`daemon.cursorCodecs == 0`、`workbench.stateTimers == 0`；④ 各代码族与总行数相对当前主干 `045b7823`（`196,232` 行）大幅净减。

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

代码大幅删改并编译全绿后，**先不盲跑重测**，必须拿当前工作树与干净基线 SHA（Open `68fa817f` / Cloud `2b5ac519`）逐项完成以下 **4 张收敛对账单**：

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
3. 运行 `python3 scripts/sync-simplicity-gate.py ratchet` 更新预算上限，暂存整步完整候选并运行 `python3 scripts/sync-simplicity-gate.py check --rev INDEX --message-file <msg>` 确认 `ok: true`；
4. 执行一次 `reviewctl.py open -> answer -> commit` 产出该里程碑的重大进展提交。

---

## 三、四大重锤战役施工单（直扑 26,000 行真实重复深水区 · 整块覆写禁止抠字）

### 0. 为什么废除旧“第一刀硬凑 2,500 行”死锁并切换为四大垂直重锤（实测复盘修正）

对 `7976fa0f` 全仓**非测试纯生产代码**逐文件实测后确认：
- 原“第一刀”里的 `router/views.rs`（仅 `550` 生产行）、`cli_front/generic.rs`（已是单一 `commands!` 宏、`1,277` 生产行）、`dataplane/sync.rs`（纯生产代码仅 `1,157` 行，其余 `1,008` 行为 `#[cfg(test)]`）在前序提交中已完成 75% 的表驱动收敛；6 个文件纯生产代码总和仅 `5,358` 行，强卡 `2,500` 行门槛只会逼出 `+442/-435` 的等长换皮，并把真正的万行重复深水区挡在门外。
- 全仓真正的 **26,000+ 行纯生产代码肥肉**高度集中在以下 4 个物理边界清晰的深水区，现直接按**单语言栈垂直打穿**重排为四大重锤战役。

### 0.1 三条强制执行手势（违者视为无效空转）

1. **先拔除绑死内部字段的旧白盒单测（明确授权 `Test-Replaced:`）**：
   - 凡直接读写私有缓存字段或内部碎片辅助函数的旧白盒单测（例如 `packages/workbench/src/session/store.test.ts` 直接塞 `cache.queries`、`machine-source.test.ts` 直接测 `advanceScopeQuery/scopeQueryRevision`、Rust 模块内针对旧扫描包装器的白盒单测），**第一步直接整段删除**，只保留/补齐针对公开 `Client` / Store / RPC 行为的契约测试，并在提交消息中逐条标注 `Test-Replaced: <old> -> <new>`。严禁为迁就旧内部白盒单测而保留冗余导出函数！
2. **整文件/整段一次性重写，严禁“窥孔式每次抠 1 个小函数”**：
   - 动手改目标核心文件时，**一次性把该文件覆写到终态大小与终态少量导出签名**，然后用秒级编译器报错（前端 `npm --prefix packages/workbench run build` 仅需 3 秒；后端 `cargo check --workspace`）一次性批量扫平全部调用点。
   - 随时自检 `git diff --numstat`：凡出现 `+400 / -400` 等长换皮，说明在造新包装壳，必须当场砍掉重来！
3. **单战役一鼓作气干穿，严禁中途停在百行级改动写阶段汇报**：
   - 在当前战役纯生产代码未达到千行级真实净减且未完成验证封印前，绝不主动收尾汇报，持续在同一战役内往下深挖直至打穿。

---

### 战役一：Workbench 前端三层重复状态削平 + 团队看板拔除手写 WebSocket（纯 TS + Python · 秒级构建反馈）
- **主刀范围与真实基线**：
  - `packages/workbench/src/protocol/scope-cache.ts`（`836` 生产行）
  - `packages/workbench/src/workspace/directory.ts`（`688` 生产行）+ `protocol/{scopes,history-cache}.ts`（`623` 生产行）
  - `packages/workbench/src/session/store.ts`（`2,099` 生产行）+ `protocol/client.ts`（`2,201` 生产行）
  - `apps/daemon/builtin-skills/genehub/references/team-template/tools/genet_builtin/board.py`（`1,205` 生产行）
- **目标真实净减**：纯生产代码净减 **`-1,500 ~ -2,400` 行**（单次构建验证仅需 3 秒 `workbench run build` + `python3 -m py_compile`）
- **精确整块手术指令**：
  1. **`board.py`（直接整段砍掉 `600+` 行手写 RFC 6455 WS 服务器与后台守护进程）**：
     - GeneHub Asset Preview 原生支持直接打开静态入口 `datas/board/index.html` 并以同目录相对路径 `fetch("./live.json")` 读取快照，根本不需要后台常驻 Python WebSocket 服务器！
     - **直接整段删除** `board.py` 中 `WS_GUID`（L26）、`ensure_board_daemon`、`ws_read_frame`、`ws_encode_frame`、`ctrl_frame`、`data_frame`、`handle_ws_client`、`serve_board`（L923–1189）以及 `BOARD_HTML` 内嵌的手写二进制帧解码/WS 握手 JS，仅保留 `build_board_live_data` 生成 `datas/board/live.json` + 轻量静态 `index.html`（轮询/刷新读取 `./live.json`），保持 CLI 子命令入口兼容（`serve`/`ensure` 直接刷新 `live.json` + `index.html` 并登记静态文件预览）。单文件直接从 `1,205` 行压至 **`<= 520` 行**！
  2. **`scope-cache.ts` + `directory.ts` + `scopes.ts` 整文件重写收口**：
     - 先删 `store.test.ts`、`machine-source.test.ts`、`client.test.ts` 中直接断言 `cache.queries`、`advanceScopeQuery`、`scopeQueryRevision`、`clearScopeQueryState` 等内部细节的白盒用例；
     - 将 `scope-cache.ts` L1–679 的 40 个查询游标/围栏/草稿碎片函数一次性整块重写为 **`<= 240` 行**的唯一 `ScopeCache`（仅保留 `objects / version / instance / listeners` + `confirmScopeOps` + `selectScopeView` + IndexedDB 持久化段 L680–836）；
     - 将 `workspace/directory.ts`（`688` 行）手写的目录分页与重排状态机压扁至 **`<= 280` 行**纯投影选择器。
  3. **`session/store.ts`（`2,099` 行）与 `protocol/client.ts`（`2,201` 行）去第二缓存**：
     - 删除 `session/store.ts` 中 `createMachineStore` 维护的平行 `timelines / patchTimeline / runtimeChanges` 第二数据副本与乐观回滚胶水，组件直接从统一缓存投影读取；删除 `client.ts` 中重复的分页/缓存中转包装（严禁新拆 `pending-input.ts` 等搬家文件）。

---

### 战役二：Daemon 会话双巨兽（`session/store.rs` + `session/manager.rs` + `inbox.rs`）深度合并与历史单轨化
- **主刀范围与真实基线**：
  - `apps/daemon/src/session/store.rs`（`4,530` 生产行 / `6,899` 总行，相对 `origin/main` 净膨胀 `+1,970` 行）
  - `apps/daemon/src/session/manager.rs`（`7,376` 生产行 / `15,618` 总行）+ `session/inbox.rs`（`841` 生产行）+ `session/rounds.rs`（`836` 生产行）
  - 小配置表：`devices.rs`、`hooks/mod.rs`、`config.rs`、`access.rs`、`agent_space.rs`
- **目标真实净减**：纯生产代码净减 **`-2,500 ~ -4,200` 行**
- **精确整块手术指令**：
  1. **直接铲平 `session/store.rs` L1431–1765 的目录扫描套娃结构体（立减 `600+` 行）**：
     - 整段压扁 `PageCatalog / HomeSeen / HomeSweep / HomePlan / Look / HomeLooked / SweepCounts / DirectorySeen / CatalogFile / ObservedFile` 这串 `dev-3` 前期叠床架屋的包装层，保留简洁直接的目录 `mtime` 增量索引与行版本产出（绝不新建 `session/page.rs` 搬家文件）。
  2. **`session/manager.rs` 三份 `SessionMeta` 合一 + 四大待决交互状态机合一**：
     - 消除 `LiveMeta` 内存副本、`MetadataObservations` 索引副本与磁盘 header 之间的重复锁同步包装（合并 `edit_meta / edit_seeded_meta / edit_user_meta / edit_locked_meta / checkpoint_meta / retry_execution_save`）；
     - 将 `inbox.rs` 排队消息、权限审批（`respond_permission`）、对话提问（`request_question`）、`provider_control.rs` 收敛为统一的会话待决交互表与恢复驱动。
  3. **会话历史线上单轨化（保持磁盘格式 100% 兼容）+ 小配置表去手写 `.lock`**：
     - 线上同步与 `TimelineView.tsx` / `testing/framework/drivers/client.ts` 统一消费 `round.trunk.*` 单轨节点与 `live` 增量，保持 `.genethub` 既有 `chat.jsonl` 与 `rounds/t-xxxx.jsonl` 磁盘账本格式 100% 兼容（严守 `journey.session.round-ledger-on-disk`）；
     - 用薄 `FileTableAdapter` 统一消除 `devices.rs`、`hooks/mod.rs`、`config.rs`、`access.rs` 的重复 `.lock` 文件锁与指纹扫描。

---

### 战役三：P1A Agent 双宿主合并 + P1B 工作子进程管道统一
- **主刀范围与真实基线**：
  - `apps/daemon/src/adapter/genet.rs`（`1,413` 生产行 / `2,297` 总行）
  - `apps/daemon/src/adapter/script/host.rs`（`1,865` 生产行 / `1,933` 总行）+ `script/{pending,providers,rpc}.rs`
  - `apps/daemon/builtin-agents/**`（`claude_family`、`cursor`、`codex`、`sdk/genehub_agent/serve.py`）
  - Preview Worker 管道 + `apps/daemon/src/speech/feedback.rs`（`667` 生产行）
- **目标真实净减**：纯生产代码净减 **`-2,200 ~ -3,600` 行**
- **精确整块手术指令**：
  1. 在 `dataplane/` 落地 `~70` 行 `StdioSyncBridge` 与 Python SDK 唯一流折叠器（保持 `genehub_agent.usage` 与 `scripts/script-agent-usage.test.py` 100% 兼容）；
  2. **合并 `GenetAdapter` 与 `script::AgentHost` 双宿主为单一子进程宿主**：统一通过 `StdioSyncBridge` 接纳 `SyncBatch + Live`，**整块删除** `ScriptState / Snapshot / SessionLink`、`script/pending.rs`、`script/providers.rs` 及 `claude/cursor/codex` 各自重复的流折叠器；
  3. Preview Worker 授权视图改走 `StdioSyncBridge`（删除私有 `register_view/revoke_view` 副本），退役 `speech/feedback.rs` 独立回执存储。

---

### 战役四：端云 Daemon ↔ Cloud Hub ↔ Console `SyncBatch` 贯通 + 同步内核尾项清扫
- **主刀范围与真实基线**：
  - Open：`apps/daemon/src/hub.rs`（`1,116` 行）+ `dataplane/sync.rs` / `workspace_views.rs` / `router.rs` 剩余冗余
  - Cloud：`worktrees/dev-3/genethub-cloud/server/src/**`（`workspace-catalog.ts`、`machine-directory.ts`）+ `console/src/**`（`diagnostics.ts` 等）
- **目标真实净减**：双仓纯生产代码合计再净减 **`-1,000 ~ -1,800` 行**（严格遵守**先 push Open `dev-3`、再验/推 Cloud `dev-3`**）
- **精确整块手术指令**：
  1. Daemon `hub.rs` ↔ Cloud Hub ↔ Console 全链路切换为 `SyncBatch { version, baseVersion, reset, ops }`（严守鉴权与零本机绝对路径泄漏边界），彻底删除收到空 `"changed"` 通知后的全量 REST 重拉与 `console/src/diagnostics.ts` 双轨拉取；
  2. 清扫 `dataplane/sync.rs`、`workspace_views.rs`、`router.rs` 残留无用辅助函数，更新 `sync-simplicity-budget.json` 与 `sync-kernel-acceptance.json` 终态门禁并完成全部收官验收。

---

## 四、防失控硬护栏与终态里程碑收官准则（杜绝“等长换皮、抠字空转、来回漂移”）

1. **权威里程碑上限统一以 `docs/proposals/sync-simplicity-budget.json` 为唯一真源（2026-12-02 校准）**：
   - 对齐最新主干 `045b7823`（`196,232` 行）`>= 18,506` 行净减硬契约：`lines.product <= 177,726`、`lines.all <= 182,635`、`daemon-state <= 25,204`、`daemon-sync <= 4,520`、`workbench-state <= 12,500`、`cli-front <= 6,650`、`protocol <= 6,061`、`lines.generated <= 8,000`。
   - **硬性禁令（严防 Goodhart 抠行退化）**：一旦 14 项 `ZERO_TARGETS == 0`、7 项 `finalPhase.exits`、3 条 `ownership` 归属链与上述里程碑上限全部达标（`MILESTONE_ALL_GREEN: True`），**绝对禁止继续做任何函数强行内联、压缩清晰局部变量或破坏存量磁盘兼容的 LOC 高尔夫！**
2. **禁止新建搬家小文件与特例路由宏**：禁止拆出 `page.rs`、`pending-input.ts` 等新碎片文件；禁止向 `router/views.rs` 增加模块专属宏分支。
3. **一次性终态集中验证与封印交付**：当前候选已全部满足里程碑上限（`lines.product = 175,379`，净减 `-19,054` 行），收官阶段只专注执行唯一一次终态回归（编译/单测/契约测试 + 同制品 `testctl` 86 项验收套件）、`sync-simplicity-gate.py check --rev INDEX --milestone --verify-adopted`、`reviewctl.py` 审查提交推送 `origin/dev-3`、`sync-kernel-completion.mjs` 核验及 `dev-3` 制品验收收尾。
