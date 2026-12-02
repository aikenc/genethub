# GeneHub 全栈跨层面状态同步统一简化提案

- **状态**：已完成全栈 7 大平面落地，2026-12-03 校准门禁（对齐 `045b7823` 主干 `>= 18,506` 行净减硬契约、存量 `.genethub` 磁盘格式 100% 兼容与防可读性劣化边界）
- **日期**：2026-12-01（2026-12-03 主干校准）
- **适用范围**：`genethub`（Open 全仓）与 `genethub-cloud`（Server 控制面与 Console 客户端）
- **源码与测量基线**：
  - 当前 Open 主干 `045b782336d19df0ba107e385f7156a058347c6c`（手写生产代码 `196,232` 行）
  - 2026-12-02 的 Open 主干 `28e79c0ed099cbac17bf3b0f1a54f90a8c9417c2`（手写生产代码 `194,433` 行）
  - Open 提案实施起点 `7976fa0f89534993ffbe27d2ad99c9bdee940e8a`（已合入最新主干并解绑死正则门禁，手写生产代码 `183,752` 行）
  - Cloud 提案实施起点 `2b5ac51995d8a9d4f363312be1b50f0f6c93f5b1`（`server/src` `11,321` 行 + `console/src` `3,957` 行 = `15,278` 行）
  - 计数口径：Open 全仓严格沿用 `scripts/sync-kernel-ledger.py`（`rustfmt 1.9.0-stable` 归一化，剔除 `#[cfg(test)]` 与测试目录）；配套参考提案：[sync-core-v6](../../../worktrees/dev-3/genethub/docs/proposals/sync-core-v6-20261108.md) · [sync-kernel-v7](../../../worktrees/dev-3/genethub/docs/proposals/sync-kernel-v7-20261108.md) · [sync-kernel-v9](../../../worktrees/dev-3/genethub/docs/proposals/sync-kernel-v9-20261115.md) · [同步框架开发引导](../../../worktrees/dev-3/genethub/docs/sync-framework-guide.md)
- **配套落地执行计划**：[sync-full-stack-landing-plan-20261201.md](./sync-full-stack-landing-plan-20261201.md)

---

## 一、设计背景与核心意图

### 1.1 前期推进复盘与两个关键纠偏

截至 Open `HEAD = 68fa817f`，虽然旧 `Request`/`Reply` 枚举、手写路由表、CLI 请求构造等表层指标已清零，较主干净减 `10,285` 行，但继续往下推进时暴露了两个根本性的视野偏差：

1. **纠偏一：不能只盯着「Daemon ↔ Workbench 主壳」，而漏掉全栈其余 6 条状态同步平面**
   - 同步框架在 [sync-core-v6](../../../worktrees/dev-3/genethub/docs/proposals/sync-core-v6-20261108.md) 设计之初，就明确以「状态、基线、兴趣、差异、意图」五要素覆盖全场景——核心协议与载体无关，既能跑在 WebSocket/Fabric/RTC 上，也天然适用于**父子进程管道（stdio/pipe）、磁盘文件观察、进程内派生、iframe `postMessage`、HTTP/SSE 云端控制面以及 CLI `--watch` 脚本编排**。
   - 前期实施把目光局限在 5 个预算目录（`60,891` 行），放任其余 `122,299` 行 Open 代码和 `15,278` 行 Cloud 代码继续使用各自手写的状态镜像、轮询和私有增量协议。
2. **纠偏二：以架构平行路径归零与新主干 `28e79c0e` 真实净减 `>= 18,506` 行为准绳，严禁破坏兼容与可读性的抠行高尔夫**
   - 早期 `174,969` 行上限由旧主干 `1fc916f7`（`193,475 - 18,506`）算出；合入当时的主干 `28e79c0e`（`194,433` 行，新增 `+958` 行独立预览与工作区主干功能）后，同等 `>= 18,506` 行净减硬契约精确平移为 **`lines.product <= 175,927`、`lines.all <= 180,836`**。
   - 评估简化成败的唯一标准是**消除重复状态机与平行协议（14 项 `ZERO_TARGETS == 0`、7 项终态退出、3 条状态归属链闭合）**；一旦全栈平行机制已清除且达成校准后的里程碑上限，**严禁为迎合脱离兼容约束的激进行数预估而破坏 `.genethub` 存量磁盘格式、删减公开 CLI schema 或把清晰函数强行内联压扁**。

### 1.2 全栈 7 大状态同步平面现状盘点（含「产生端 ↔ Daemon」及其全部同类问题）

对双仓源码逐层追踪后，全平台所有状态同步问题可完整归纳为以下 **7 个平面**（其中 P1A 与 P1B 即「执行产生端 ↔ Daemon」及其全部同构父子进程/宿管问题）：

| 平面编号 | 同步边界 | 涉及代码规模 | 现状事实与重复造轮子证据 | 统一简化方向 |
|---|---|---:|---|---|
| **P1A** | **Agent 执行产生端 ↔ Daemon** | `26,567` 行 | ① **两套平行父子协议**：内置 Rust Agent 走私有 JSONL（`adapter/genet.rs` `1,413` 行），Python 脚本 Agent 走双向 JSON-RPC `state`/`request.open`（`adapter/script/host.rs` `1,865` 行 + `serve.py` `850` 行），两边把同一套能力、目录、审批、轮次事件翻译两遍；② **三道状态镜像**：子进程态 → `host.rs` 的 `Snapshot`/`ScriptState`/`SessionLink` + `pending.rs` 独立落盘 + `providers.rs` 反向拉取 → `RegistryProjection`/`SessionManager`；③ `claude_family/replay.py`、`codex`、`cursor` 各自手写流状态折叠。 | 统一父子 stdio 为标准 **`SyncBatch`（推能力/目录/待决请求/已确认轮次项，收 Provider 配置）+ `Live`（推活跃项增量）**；合并 `genet.rs` 与 `script/host.rs` 状态接纳器，删除中间 `Snapshot` 与 `pending.rs`；Python SDK 共用单一流折叠器。 |
| **P1B** | **其他工作子进程 / 宿管 ↔ Daemon（P1A 同类问题）** | `21,910` 行 | ① **Preview Worker ↔ Daemon**（`preview_data.rs` `1,116` 行）：通过私有 stdin 管道手写 `register_view`/`revoke_view` 命令流复制 `Views` 授权租约表；② **Speech Runtime ↔ Daemon**（`speech/` `3,949` 行）：自建探测缓存、`context_revision` 对账与 `speech/feedback.rs`（`667` 行）独立磁盘回执存储；③ **Capture Worker ↔ Daemon**（`capture/` `3,246` 行）：手写 `Health` JSON、`RemoteDesktopLease`、`policy_epoch` 状态拼装；④ **Desktop / CLI Supervisor / Host ↔ Daemon**（`11,588` 行）：升级进度与端点健康在四进程间靠各自轮询状态文件同步。 | 管道控制面统一传输 `SyncBatch`（如 Daemon 向 Preview Worker 同步活跃 `PreviewGrant` 集合）；语音探测/会话状态/反馈回执、Capture 健康与租约、跨进程升级状态全部收归标准 `Projection` 对象与统一文件状态表。 |
| **P2** | **磁盘 / OS 事实 ↔ Daemon 内存** | `13,504` 行 | `Projection` 目前只管内存以上；内存以下在 `session/store.rs`（`4,516` 行）、`workspace.rs`（`2,301` 行）、`access.rs`、`hooks/`、`config.rs`、`processes.rs` 中重复实现了 **6 套**冷热指纹扫描、文件锁、原子写确认、坏文件保留与墓碑管理。 | 在 `dataplane/` 抽一层约 `140` 行的通用 **`FileTableAdapter<K, V>`**，把磁盘目录/OS 观测直接变成 `ObjectRows` 的上游 `Source`，各模块只保留物理格式编解码与校验。 |
| **P3** | **Daemon 内部「基础事实 → 多维派生视图」** | `14,140` 行 | ① `Projection` 仅支持单一下游（`Option<Projection>`），导致 `session/manager.rs`（`7,362` 行）手工拼装目录、分页、变更页、项目计数、概览、协调摘要，并手工 `commit_confirmed_many`；② 旧整包 `history_snapshot` 与新 `RoundTrunk` 节点双轨并存；③ `inbox.rs`、`provider_control.rs`、`artifacts.rs` 各写一套持久化动作/队列状态机。 | `Projection` 支持多下游依赖级联 + `ObjectView` 声明式派生；退役 `history_snapshot` 整包叙事路径；收件箱与长动作回执统一建模为带 `opId` 主键的普通 `ObjectRows` 对象。 |
| **P4** | **Daemon ↔ 全形态客户端（Workbench / Preview / 沙箱 / CLI / Speech）** | `47,780` 行 | ① Workbench `session/store.ts`（`2,155` 行）仍充当第二缓存，`history-cache.ts` + `TimelineView.tsx` 维护双轨历史与本地回执对账；② **Preview 子世界（`11,381` 行）完全游离于 `sync` 之外**：`preview_feedback` 在单个 `act` 里隧道化手写 `open/upsert/remove` CRUD，`preview/storage.ts` 在 `postMessage` 上手写 `localStorage` 快照 diff；③ CLI `cli_front`（`7,263` 行）保留专用分页循环与 `file.rs` 私有回执表。 | 主壳、Preview 页、iframe `postMessage` 存储桥、语音前端、CLI 全面统一到 `SyncBatch` + 单一 `ScopeCache` + `useScope`；彻底删除第二缓存、隧道 CRUD、写后手动 `refresh()` 与专用分页器。 |
| **P5** | **Daemon ↔ Cloud Hub ↔ Cloud Console** | `16,333` 行 | ① Daemon → Hub：`workspace-catalog.ts` 独立发明 `{ generation, revision, replacesGeneration, workspaces }` 整表同步协议；② Hub → Console：`machine-directory.ts` 轮询序列化比较后发空 SSE `{ event: "changed" }`，Console 收到后再全量重拉 REST API；③ `console/src/diagnostics.ts`（`1,542` 行）手工双轨拉取 `narrativePages` 与 `roundPages`。 | Daemon→Hub 名册上报与 Hub→Console 机器/工作区 SSE 统一采用 `SyncBatch { version, baseVersion, reset, ops }` 增量/重置帧（保持鉴权与零路径隐私边界）；Console 复用 `ScopeCache` 接纳增量并只读单轨轮次节点。 |
| **P6** | **多机团队编排与实时作战看板 ↔ Daemon** | `12,440` 行 | `board.py`（`1,182` 行）用 Python 标准库从零手写 RFC 6455 WebSocket 服务端并周期轮询 `genet session list` 拼装 `live.json`；`team.py`（`5,095` 行）+ `tasks.py`（`886` 行）靠定时全量拉会话列表甚至匹配错误文案判断死轮次。 | `board.py` 删除手写 WebSocket 服务，直接由 `genet sync --watch` 增量流与平台内置 Preview 承载实时看板；`team.py` 改用结构化会话/轮次状态与 `--since` 增量游标对账。 |

### 1.3 典型端到端场景对比（改前 vs 改后）

1. **场景 A：Python 脚本 Agent 启动、上报模型目录并发起用户授权卡片（跨 P1A → P3 → P4）**
   - **改前**：Python 子进程发私有 JSON-RPC `state` 和 `request.open` → `script/host.rs` 锁住 `Snapshot` 更新 `ScriptState`、调用 `script/pending.rs` 写独立 JSON 文件、再调 `RegistryProjection` 写入一份副本 → `router/views.rs` 再包一层导出给 Workbench → `AgentRequestDialog` 回答后再反向穿透三层清理。启动与首帧 `state` 之间还存在空窗，需 `ensure_settled` 阻塞等待。
   - **改后**：Python SDK 在握手首包直接发出 `SyncBatch(reset=true, ops=[Put("agent", info), ...])`；Daemon `StdioSyncBridge` 校验边界后直接提交至 `RegistryProjection`（待决请求统一由 `FileTableAdapter` 落盘，无 `pending.rs`）；Workbench `useScope("agents")` 与 `useScope("agent-requests")` 直接收到同一份对象差异。三道镜像缩为一处权威状态。
2. **场景 B：打开独立文件预览并添加批注 / 持久化 H5 `localStorage`（跨 P1B → P2 → P4）**
   - **改前**：Daemon 用私有管道命令把授权同步给 `preview_data` Worker；浏览器在 iframe 内靠 `genehub-preview-storage-seed` 自定义消息整包拷贝 `localStorage`；用户写批注调用 `act("preview.feedback", { kind: "upsert", expectedRevision })`，`fileFeedback.ts` 用 `useRef` 手工拼合草稿与回执，主工作台另一窗口不会自动同步。
   - **改后**：Daemon→Worker 授权表、iframe↔宿主 `localStorage` 键值表、文件预览批注草稿全部走 `SyncBatch (Put/Remove)`；前端统一 `useScope` 订阅 + `act(..., { ifToken })` 提交，多窗口与分享访客自动实时一致。
3. **场景 C：新增工作区后同步至 Cloud 控制台（跨 P2 → P3 → P5）**
   - **改前**：`workspace.rs` 扫盘后编码快照，为 `hub.rs` 再经 `catalog_after` 反序列化拼出整表 `{ generation, revision, workspaces }` `PUT` 到 Cloud；Cloud 写库后 `machine-directory.ts` 序列化整张表比对字符串，向浏览器发空 SSE `"changed"`；Console 再发 HTTP GET 全量重拉。
   - **改后**：`workspace.rs` 的 `ObjectView` 确认变更后级联唤醒 `hub_sync`，`hub.rs` 直接发送增量 `SyncBatch` 到 Cloud，Cloud 直接将脱敏后的 `SyncBatch` 经 SSE 推入 Console `ScopeCache`，全程零整表重传、零手动 `onRefresh()`。

---

## 二、核心原理与极简框架边界

### 2.1 一个闭环覆盖全栈：不扩建重型内核，只复用同一状态方程

所有跨进程、跨磁盘、跨网络的同步场景，数学本质完全相同：

```text
State_n = Apply(State_{n-1}, SyncBatch { version, baseVersion, reset, ops: [Put | Remove] })
```

- **写路径（状态变更）**：任何意图通过 `Call(key, name, args, ifToken?, opId?)` 进入唯一权威所有者，在 `Projection::commit_confirmed` 串行锁内完成条件版本校验、幂等查重、物理持久化和内存 `ObjectRows` 更新，单调推进 `revision`。
- **读路径（最终同步）**：消费方（无论是浏览器、CLI、Cloud Hub 还是子进程 Worker）携带已知 `known` / `knownItems` / `cursor` 建立观察；源端只计算当前最新状态相对已知基线的 `Put` / `Remove` / `reset` 差异（无需保存历史事件队列，慢消费自动合并脏键）；正在生成的高频流（LLM 吐字、ASR 临时词）仅通过 `Live` 写入消费端瞬态槽 `ScopeCell`，阶段结束即由已确认节点覆盖收敛。

### 2.2 框架层仅需补齐的 3 个轻量通用端口（共约 `+280 ~ +360` 行）

现有内核（`packages/proto/src/sync.rs` 55 行、`object_versions.rs` 366 行、`dataplane/sync.rs` 核心约 900 行、`scope-cache.ts` 877 行）已具备完整的数据结构。要统合上述全部 7 大平面，**不需要增加任何新的状态机概念**，只需在 `dataplane/` 内补齐 3 个与业务无关的薄端口：

1. **`StdioSyncBridge`（约 `70` 行）**：将现有 `SyncBatch` / `Call` / `Live` JSON 帧直接承载在父子进程 `AsyncRead + AsyncWrite` 管道上，统一服务 Agent 子进程（P1A）与 Preview/Speech/Capture Worker（P1B）。
2. **`FileTableAdapter<K, V>`（约 `140` 行）**：将 `fs_observe` + `fs_stamp` + `Projection::reconcile_snapshot` + `ObjectRows` 封装为声明式文件表数据源，统一处理按需监听休眠、原子写锁、不可读键 `retain` 与删除墓碑，统一服务所有磁盘状态源（P2）。
3. **泛型分页游标 + 多下游 `Projection` 级联 + 薄 `op_id` 回执表（约 `90–130` 行）**：把 `sync.rs` 中写死会话字段的分页锚点泛化为 `PageScope<Q, A>`；把 `Projection` 的单个 `dependent: Option<Projection>` 扩为切片列表以支持多派生视图自动失效（P3）；提供通用 `(op_id, args_digest) -> Receipt` 查存辅助。

### 2.3 明确留在状态同步之外的纯粹底座（保持不动，绝不硬塞或误删）

Open 仓中有 **`34,112` 行（216 个文件）** 属于纯粹的传输、密码学、WASI 运行时与通用 UI 原语底座（如 `transport/fabric.rs`、`workbench/src/fabric/endpoint.ts`、`apps/relay`、`dataplane/rtc.ts`、`packages/wasi-guest`、`packages/http`、`frontdoor/perms.rs`、`theme.css` 等），加上各业务模块内部的 LLM 推理协议、工具沙箱执行、音视频硬件采集编码、SQLite 事务与页面视觉排版——这些是真正的领域核心与底座，本提案 **0 删减业务能力、0 触碰加密与安全边界**。

---

## 三、全栈 11 个子系统事实拆解、改法与预计代码规模

以下将 Open 全仓 `183,190` 行手写生产代码**无重叠、无遗漏**地划分为 `M01–M10`（共 `149,078` 行）与纯底座 `REST`（`34,112` 行），并将 Cloud 仓 `server/src + console/src`（`15,278` 行）列为 `M11`。每个模块均先给出**真实代码构成拆解（不可省核心 vs 现存同步冗余）**，再推导改法与增减区间。

### M01. 同步内核、协议包与路由分派层（对应核心底座 + P3/P4 入口）
- **文件范围与当前实测**：**`11,682` 行**（27 个文件：`packages/proto/src/*` `5,998` 行；`dataplane/{endpoint,sync,object_versions,workspace_views,live,sync_publication}.rs` `3,613` 行；`router.rs` `1,454` 行 + `router/views.rs` `617` 行）。
- **代码事实拆解**：
  - **不可省核心（约 `8,600` 行）**：领域实体 schema（`domain.rs` 等约 `3,800` 行）、多路流控与字节背压（`endpoint.rs` 核心约 `1,150` 行）、同步内核与 `ObjectRows` 本体（约 `1,650` 行）、连接主体鉴权与注册表派生宏（约 `1,100` 行）、二进制媒体/终端帧头（约 `900` 行）。
  - **现存同步与过渡冗余（约 `3,082` 行）**：① `proto/src` 中为双轨历史、专用分页和隧道动作保留的冗余类型（`rpc.rs` 专用页结构、`preview_feedback.rs` 隧道请求枚举、`provider_control.rs` `Get` 变体等约 `950` 行）；② `router.rs` + `router/views.rs` 中大量只做参数二次拆装、错误文本匹配、`SessionHistoryQuery::{Window, Layer}` 双轨分流、`catalog.revision` 旁路塞值的中间层胶水（约 `1,350` 行）；③ `sync.rs` 中绑死会话字段的 `SessionPageScope` 与按 `ViewMode` 硬编码的特例分支（约 `782` 行）。
- **具体改法与目标形态**：
  1. **收口服务端同步内核自身的“三套容器 + 九分支路由宏”（关键纠偏）**：`dataplane` 内部当前并存着 `ObjectRows` 行版本表、`sync.rs`（L517–880）遗留的 `SourceSnapshot` + `Snapshot(Objects)` 全量 JSON map diff，以及 `workspace_views.rs` 的独立 `Observations` 容器；彻底删除 `SourceSnapshot` 与全量 JSON diff（单值视图统一视为单 key `ObjectRows`），并将 `router/views.rs`（`659` 行）中 9 种特例分派宏压平为单一的 `Table / Stream` 绑定；
  2. 落入第 2.2 节所述的 **3 个通用薄端口**（`StdioSyncBridge`、小表专用 `FileTableAdapter`、多下游 `Projection` 级联，共 `+220 ~ +300` 行）；
  3. 删除 `router.rs` 中无业务判断的中转包装函数，同步清理 `proto/src` 中退役的旧快照结构（**严禁把高内聚鉴权模块强拆成十几个顶层注册项或向 `router/views.rs` 宏注入业务 `$peer` 参数**）。
- **预计增减与目标规模**：新增 **`+220 ~ +300` 行**，删除 **`-2,000 ~ -2,500` 行**，**净减 `-1,700 ~ -2,280` 行** → 目标规模 **`9,400 ~ 9,980` 行**。

---

### M02. Agent 执行产生端与 Adapter 桥接层（对应平面 P1A：`执行产生端 ↔ Daemon`）
- **文件范围与当前实测**：**`26,567` 行**（87 个文件：`apps/daemon/src/adapter/*` `6,056` 行；`apps/daemon/builtin-agents/*` `12,950` 行；`apps/agent/src/*` `7,561` 行）。
- **代码事实拆解**：
  - **不可省核心（约 `20,800` 行）**：`apps/agent` 的 OpenAI/Anthropic 流式推理、工具沙箱执行（bash/fs/search/diff/media）与上下文压缩（约 `6,400` 行）；`builtin-agents` 对 Claude/Codex/Cursor 外部 CLI 的参数构造、专属输出词法解析与 Python 环境管理（约 `10,100` 行）；`adapter/` 的进程拉起、崩溃退避、目录发现与 token 计费（约 `4,300` 行）。
  - **现存同步与多套协议冗余（约 `5,767` 行）**：
    1. **双栈父子协议重复建设**：`adapter/genet.rs`（`1,413` 行）与 `adapter/script/host.rs`（`1,865` 行）+ `script/rpc.rs` + `serve.py`（`850` 行）各自实现了一套父子通信、会话重连、能力探测、权限问答与轮次事件状态机（约 `3,200` 行重复）；
    2. **宿主侧三道镜像与私有落盘**：`host.rs` 维护 `Snapshot`/`ScriptState`/`SessionLink` 中间态，并用 `script/pending.rs`（`62` 行）做独立磁盘持久化、用 `script/providers.rs` 做反向 RPC 查询（约 `950` 行）；
    3. **各第三方包装器重复折叠状态**：`claude_family/replay.py`（`947` 行）、`cursor_print.py`（`923` 行）、`codex/agent.py`（`909` 行）、`codex_translate.py`（`773` 行）各自重复实现消息/工具调用增量聚合与本地转录状态追踪（约 `1,617` 行）。
- **具体改法与目标形态**：
  1. **统一父子进程协议**：内置 Rust `apps/agent` 与 Python `genehub_agent/serve.py` 统一使用 `StdioSyncBridge`——子进程将 `AgentInfo`/`Catalog`、待决 `AgentUserRequest`、已封存条目与 `PersistHandle` 作为 `SyncBatch` 状态输出，活跃流式输出走 `Live` 帧；Daemon 将已授权 `ProviderConfig` 作为只读 `SyncBatch` 推给子进程，废除 `providers.rs` 反向查询；
  2. **合并 `GenetAdapter` 与 `ScriptAdapter` 状态宿主**：Daemon 侧共用同一套子进程状态接纳器，直接写入 `RegistryProjection` 与会话 `ObjectRows`，彻底删除 `ScriptState`、`Snapshot`、`script/pending.rs` 及 `genet.rs` 的独立翻译栈；
  3. **SDK 内置单一流状态折叠器**：在 `builtin-agents/sdk` 收敛统一的 Turn/Item 聚合器，各外部 Agent 脚本只保留行级格式映射。
- **预计增减与目标规模**：新增 **`+320 ~ +420` 行**，删除 **`-3,100 ~ -3,900` 行**，**净减 `-2,680 ~ -3,580` 行** → 目标规模 **`22,990 ~ 23,890` 行**。

---

### M03. 其他本机工作进程与宿管控制层（对应平面 P1B：P1A 的全部同类父子进程/宿管问题）
- **文件范围与当前实测**：**`21,910` 行**（67 个文件：`preview_data.rs` + `preview_data/*` + `static_preview.rs` `3,127` 行；`daemon/src/speech/*` `3,949` 行；`apps/capture/src/*` `3,246` 行；`apps/host/src/*` `5,599` 行；`apps/cli/src/*` `4,769` 行；`apps/desktop/src-tauri/*` `1,220` 行）。
- **代码事实拆解**：
  - **不可省核心（约 `18,900` 行）**：TLS/HTTP 文件流服务、WASI Host 装载与沙箱能力绑定、系统服务管理（launchd/systemd/WSL）、屏幕/音频原生采集编码与远程输入守卫、ASR 进程音频流、Tauri 原生窗口与托盘。
  - **现存跨进程自建同步负担（约 `3,010` 行）**：① `preview_data.rs` + `static_preview.rs` 手写管道 `register_view`/`revoke_view` 命令与 `Views` 副本同步（约 `550` 行）；② `speech/mod.rs`（`1,652` 行）+ `speech/feedback.rs`（`667` 行）自建探测缓存、`context_revision` 锁与独立磁盘反馈回执存储（约 `950` 行）；③ `capture/src/state.rs`（`648` 行）手写健康度/租约/策略代际 JSON 同步（约 `480` 行）；④ `cli/src/update`、`host/src/update.rs`（`621` 行）、`desktop/src-tauri/src/daemon.rs`（`634` 行）跨四进程重复定义升级阶段与端点存活轮询（约 `1,030` 行）。
- **具体改法与目标形态**：
  1. Preview Worker 管道改由 `StdioSyncBridge` 同步活跃 `PreviewGrant` 对象表，删除私有控制动词与副本管理；
  2. `speech/` 的 runtime 能力状态、识别阶段状态及用户选词反馈回执统一接入 `Projection` + `FileTableAdapter`，退役 `speech/feedback.rs` 独立回执存储层；
  3. Capture 进程健康/租约状态与 Host/CLI/Desktop 的升级状态统一到共享状态对象 schema 与 `SyncBatch`/单点原子状态表，消除重复轮询拼装。
- **预计增减与目标规模**：新增 **`+180 ~ +250` 行**，删除 **`-1,550 ~ -2,050` 行**，**净减 `-1,300 ~ -1,870` 行** → 目标规模 **`20,040 ~ 20,610` 行**。

---

### M04. 磁盘与 OS 事实源适配层（对应平面 P2：`磁盘/OS 事实 ↔ Daemon 内存`）
- **文件范围与当前实测**：**`13,504` 行**（16 个文件：`session/store.rs` `4,516` 行、`workspace.rs` `2,301` 行、`access.rs` `1,267` 行、`hooks/*` `1,254` 行、`config.rs` `1,092` 行、`processes.rs` + `process_observation.rs` `781` 行、`space_descriptor.rs` `537` 行、`devices.rs` `512` 行、`agent_space.rs` `357` 行、`fs_observe.rs` + `fs_stamp.rs` `347` 行、`file_access.rs` `338` 行、`updates.rs` `202` 行）。
- **代码事实拆解**：
  - **不可省核心（约 `8,900` 行）**：会话 `.genethub` JSONL 物理编解码与历史兼容、`.code-workspace` 与 Space 描述符解析、OS 路径权限与符号链接安全检查、设备密钥校验、Hook 进程调度执行、OS 进程树采样。
  - **现存双向同步重复负担（约 `4,604` 行）**：① `session/store.rs` 中约 `1,800` 行的 `PageCatalog` 内存窗口、`confirmed_window`/`metadata_window`/`catalog_changes`、`publish_catalog` 及 `creation_intent` 锁表；② `workspace.rs` 中约 `900` 行的冷热扫描对账、多套快照重编码（`summary_objects_versioned`/`summary_snapshot`/`catalog_after`）及独立唤醒；③ `hooks/`、`config.rs`、`access.rs`、`devices.rs`、`agent_space.rs` 重复编写的指纹轮询、`.lock` 文件、原子写确认与手工多处失效通知（约 `1,904` 行）。
- **具体改法与目标形态**：
  1. **严格按规模分层，不拿小表适配器硬套 3 万会话目录（关键纠偏）**：`FileTableAdapter<K, V>` 仅用于收编 `devices.rs`、`hooks/*`、`config.rs`、`access.rs`、`agent_space.rs`、`file_access.rs` 等几十~几百条规模的小配置表，直接拔掉这些文件里重复手写的指纹扫描、`.lock` 文件与多处失效胶水；
  2. **回退/压扁 `session/store.rs` 相对 `origin/main` 膨胀的近千行过度抽象**：保留上万会话冷启动必需的路径 `mtime/size` 局部索引核心，但直接删除 `dev-3` 前期叠床架屋造出的 `HomeSeen / HomeSweep / HomePlan / HomeLooked / SweepCounts / DirectorySeen` 等多层扫描包装结构体，合并会话单写锁表；`workspace.rs` 只维护单一 `ObjectView<WorkspaceId, _, WorkspaceRecord>`。
- **预计增减与目标规模**：新增 **`+160 ~ +240` 行**，删除 **`-2,400 ~ -3,200` 行**，**净减 `-2,160 ~ -3,040` 行** → 目标规模 **`10,460 ~ 11,340` 行**。

---

### M05. Daemon 内部核心状态与多维派生层（对应平面 P3：`基础事实 → 派生视图`）
- **文件范围与当前实测**：**`14,140` 行**（18 个文件：`session/manager.rs` `7,382` 行、`inbox.rs` `869` 行、`rounds.rs` `837` 行、`state.rs` `829` 行、`agent_routing.rs` `801` 行、`artifacts.rs` `623` 行、`provider_control.rs` `587` 行等）。
- **代码事实拆解**：
  - **不可省核心（约 `9,000` 行）**：会话生命周期与轮次执行控制（启动、取消、中断、Fork 树构造、外部会话导入、上下文种子生成、附件/图片落盘、能力标签路由算法）。
  - **现存三大核心内耗（约 `5,140` 行）**：① **`SessionMeta` 三副本锁同步**（`LiveMeta` 内存可变副本 ↔ `MetadataObservations` 索引副本 ↔ 磁盘 header，光 `edit_meta / edit_seeded_meta / edit_user_meta / edit_locked_meta / checkpoint_meta / retry_execution_save` 就上千行）；② **待决交互四分裂**：`inbox.rs`（`869` 行）排队消息、权限审批（`respond_permission`）、对话提问（`request_question`）、`provider_control.rs` 写了 4 套高度同构的持久化挂起—恢复—重连投递状态机（合计 `2,000+` 行）；③ **会话历史实时双写**：每轮同时往 `chat.jsonl` 叙事账本和 `rounds/t-xxxx.jsonl` 过程账本双写双索引（因旧 `RoundTrunk` 未包含 `userMessage` 与结轮正文）。
- **具体改法与目标形态**：
  1. **元数据单行化**：`Live` 与目录索引共享单一 `SessionMeta` 版本行与同一提交通道，砍掉三副本同步包装；
  2. **待决交互持久化与恢复边界收敛**：统一排队消息、权限审批、对话提问、Provider 确认的 `opId / requestId` 持久回执与恢复边界，同时保留四者各自独立的业务语义与超时规则，不强造有损泛化外壳；
  3. **传输与消费单轨化 + 磁盘账本 100% 兼容（2026-12-02 实测校准）**：线上同步、工作台与 Console 消费端彻底退役 `history_snapshot` 整包叙事路径，统一消费 `round.trunk.*` 轮次节点与 `live` 增量；物理落盘层严格遵循 `sync-kernel-v9 §3` 与 `round-ledger-on-disk` 契约，100% 保持 `.genethub` 既有 `chat.jsonl` 与 `rounds/t-xxxx.jsonl` 磁盘格式及存量会话读写兼容。
- **预计增减与目标规模（保留磁盘兼容与安全边界）**：净减 **`-1,800 ~ -2,400` 行** → 实测收敛规模约 **`11,800 ~ 12,300` 行**。

---

### M06. Workbench 协议、规范化缓存与会话/目录核心（对应平面 P4 主工作台核心）
- **文件范围与当前实测**：**`19,758` 行**（66 个文件：`packages/workbench/src/protocol/*` `4,980` 行、`session/*` `12,743` 行、`workspace/*` `2,035` 行）。
- **代码事实拆解**：
  - **不可省核心（约 `13,800` 行）**：多载体连接管理（WS/Fabric/RTC 切换与租约续期）、单一响应式键值表缓存、消息时间线富媒体渲染（`Markdown.tsx`、工具调用块、代码块、输入编辑器、Fork 交互界面）。
  - **现存多层缓存与手工同步负担（约 `5,958` 行）**：① **`scope-cache.ts`（`877` 行、47 个导出函数！）自身未收口**，同时维护 `ScopeCell`（单值）、`ScopeObjects`（键值）、`ScopeView`（查询局部视图）与 `history-cache.ts` 四套形态；② `workspace/directory.ts`（`707` 行）在缓存之上又手写了一整套目录分页与重排状态机；③ `session/store.ts`（`2,178` 行）中的 `createMachineStore`（近 `1,000` 行）用 Zustand 手工维护 `timelines`、`patchTimeline`、`runtimeChanges` 乐观覆盖回滚与断线清理；④ `TimelineView.tsx`（`2,288` 行）在内存手工缝合四路历史数据。
- **具体改法与目标形态**：
  1. **`scope-cache.ts` 压至 `< 260` 行唯一响应式键值表**：废除 `ScopeCell / ScopeObjects / ScopeView` 三分天下与 47 个碎片导出函数，统一为单一表结构；
  2. **砍薄 `directory.ts` 与 `session/store.ts` 镜像层**：移除 `directory.ts` 的手工对账重排状态机，移除 `session/store.ts` 里的 `timelines / patchTimeline` 第二数据缓存（禁止新拆 `pending-input.ts` 等搬家小文件）；
  3. 配合 M05 自包含单轨轮次视图，简化 `TimelineView.tsx` 的多路缝合逻辑。
- **预计增减与目标规模（纯生产逻辑）**：新增 **`+200 ~ +280` 行**，删除 **`-3,200 ~ -4,200` 行**，**净减 `-2,920 ~ -4,000` 行** → 目标规模 **`15,750 ~ 16,830` 行**。

---

### M07. Workbench 业务面板与语音前端（对应平面 P4 子面板）
- **文件范围与当前实测**：**`9,378` 行**（42 个文件：`app/*` `2,065` 行、`speech/*` `2,476` 行、`agents/*` `1,761` 行、`settings/*` `1,077` 行、`devices/*` `723` 行、`files/*` `505` 行、`hub/*` `345` 行、`processes/*` `168` 行、`changes/*` `146` 行、`logs/*` `112` 行）。
- **代码事实拆解**：
  - **不可省核心（约 `7,300` 行）**：工作台壳布局、各设置表单、配对引导、文件树/变更对比展示、麦克风音频采集与波形 UI。
  - **现存自管状态负担（约 `2,078` 行）**：① `speech/useSpeechInput.ts`（`930` 行）+ `speech/client.ts`（`502` 行）在前端手写探测缓存、上下文版本追踪与选词回执状态机（约 `750` 行）；② `ProviderManager.tsx`（`533` 行）等 Agent 配置弹窗手写多步轮询状态机（约 `580` 行）；③ `WorkbenchApp.tsx`（`1,448` 行）跨层状态中转与各面板写后手动 `refresh()`（约 `748` 行）。
- **具体改法与目标形态**：语音状态与校对回执、Provider 配置卡片全部改用 `useScope` 订阅对应 `Projection` 视图；删除所有写后手动 `refresh()` 与顶层数据搬运 props。
- **预计增减与目标规模**：新增 **`+120 ~ +170` 行**，删除 **`-1,250 ~ -1,650` 行**，**净减 `-1,080 ~ -1,530` 行** → 目标规模 **`7,850 ~ 8,300` 行**。

---

### M08. Preview 全栈子世界与沙箱桥（对应平面 P4 Preview & iframe 同步孤岛）
- **文件范围与当前实测**：**`11,381` 行**（30 个文件：`packages/workbench/src/preview/*` `8,954` 行、`apps/daemon/src/preview_feedback.rs` `1,281` 行、`dataplane/service_preview.rs` `638` 行、`dataplane/preview.rs` `508` 行）。
- **代码事实拆解**：
  - **不可省核心（约 `8,500` 行）**：多格式静态/动态资产渲染、相对路径模块重写、DOM 锚点定位与画布标注绘制、WebRTC/HTTP 实时预览桥、分享范围安全校验。
  - **现存三套自建同步负担（约 `2,881` 行）**：① `preview_feedback.rs` + `fileFeedback.ts` + `PreviewAnnotation.tsx` 在单个 `act("preview.feedback")` 内隧道化手写 `open/draft/upsert/remove` CRUD、锁表与版本合并（约 `1,150` 行）；② `preview/storage.ts`（`284` 行）+ `preview_data/review.rs` 手写 `postMessage` 沙箱 `localStorage` 快照 diff（约 `320` 行）；③ `AssetPreviewPage.tsx`（`1,820` 行）+ `PreviewRuntimeControls.tsx`（`836` 行）+ `service_preview.rs` 手工同步服务运行态、pin 状态与重载通知（约 `1,411` 行）。
- **具体改法与目标形态（关键纠偏：严禁拆碎高内聚鉴权入口）**：
  1. **保持 `preview_feedback` 访客 `ShareLink / PeerAccess` 鉴权入口内聚**：**严禁把 `preview_feedback` 拆成十几个顶层注册表动作或为它修改 `router/views.rs` 增加 `$peer` 宏列**（实测证明强拆会导致 `proto + registry + router` 膨胀 `+300` 行）；仅对真正跨窗口共享的草稿状态与 `service_preview` 运行态暴露单个聚合观察视图，消除前端轮询；
  2. 沙箱 iframe `localStorage` 同步直接收发轻量差异批次，删除重复全量拷贝。
- **预计增减与目标规模**：新增 **`+80 ~ +120` 行**，删除 **`-750 ~ -1,100` 行**，**净减 `-630 ~ -1,020` 行** → 目标规模 **`10,360 ~ 10,750` 行**。

---

### M09. CLI 通用客户端层（对应平面 P4 CLI 消费端）
- **文件范围与当前实测**：**`7,263` 行**（`apps/daemon/src/cli_front/*` 全部 20 个文件）。
- **代码事实拆解**：
  - **不可省核心（约 `5,500` 行）**：目标定位与跨机连接拨号、`shell`/`pty`/流式对话终端 I/O、文件分块续传与原子校验落盘、本机配对引导、输出格式化与公开 CLI schema 合同。
  - **现存同步与二次分派冗余（约 `1,763` 行）**：① **`generic.rs`（`1,267` 行，`dev-3` 前期为应付旧 `cli.replyMatches` 门禁新增的手写解析器）+ `query.rs`（`846` 行手写 JSON Schema 拼装器）** 把同一套命令参数定义写了两遍（约 `1,000` 行冗余）；② `file.rs`（`882` 行）与其余子命令中的冗余状态包装（约 `763` 行）。
- **具体改法与目标形态**：从单一命令/注册表元数据**同源生成**参数解析与 `genet schema` 输出（保持公开 CLI schema `d3ac1303` 字节 100% 不变），砍掉 `generic.rs` 与 `query.rs` 的双份手写表；精简子命令包装。
- **预计增减与目标规模**：新增 **`+120 ~ +160` 行**，删除 **`-1,100 ~ -1,500` 行**，**净减 `-940 ~ -1,380` 行** → 目标规模 **`5,880 ~ 6,320` 行**。

---

### M10. Daemon 端 Hub 桥接与多机团队编排层（对应平面 P5 Daemon 侧 + P6 团队与看板）
- **文件范围与当前实测**：**`13,495` 行**（16 个文件：`daemon/src/{hub,remote}.rs` `1,055` 行；`daemon/builtin-skills/genehub/*` `12,440` 行，含 `team.py` `5,095`、`spacebuilder.py` `4,452`、`board.py` `1,182`、`tasks.py` `886`）。
- **代码事实拆解**：
  - **不可省核心（约 `10,900` 行）**：设备配对码握手与通道票据交换、`spacebuilder.py` 脚手架生成、团队角色编排策略与质量门逻辑、看板页面 HTML/CSS 视图结构。
  - **现存自建同步负担（约 `2,595` 行）**：① `hub.rs` 为推送工作区目录单独维护的 `generation/revision` 整表重发状态机（约 `260` 行）；② `board.py` 用 Python 标准库从零手写的 RFC 6455 WebSocket 服务器、HMAC 帧握手与周期全量轮询聚合器（约 `650` 行）；③ `team.py` + `tasks.py` 中全量轮询 `session list`、按错误文案猜测死轮次及多处本地状态文件对账胶水（约 `1,685` 行）。
- **具体改法与目标形态**：
  1. `hub.rs` 订阅 `workspace` `ObjectView` 下游，直接以 `SyncBatch` 向 Cloud Hub 增量同步工作区名册；
  2. `board.py` 删除自建 RFC 6455 WebSocket 服务，改为通过 `genet sync --watch` 增量流更新看板状态，交由平台原生 Preview 通道实时呈现；
  3. `team.py` / `tasks.py` 改读结构化 `session.summary` / `round` 状态与 `--since` 增量游标，移除全量扫描与文案匹配。
- **预计增减与目标规模**：新增 **`+180 ~ +260` 行**，删除 **`-1,550 ~ -2,100` 行**，**净减 `-1,290 ~ -1,920` 行** → 目标规模 **`11,575 ~ 12,205` 行**。

---

### M11. Cloud Hub 控制面与 Console 客户端（对应平面 P5 Cloud 仓：`genethub-cloud`）
- **文件范围与当前实测**：**`15,278` 行**（`server/src/*` `11,321` 行 + `console/src/*` `3,957` 行；不含发布部署脚本 `2,664` 行）。
- **代码事实拆解**：
  - **不可省核心（约 `12,900` 行）**：账号认证与会话管理、SQLite 持久化与审计、Fabric 路由签发与限流、用户反馈脱敏归档、Console 账号与引导界面。
  - **现存平行同步负担（约 `2,378` 行）**：① `server/src/http/workspace-catalog.ts`（`300` 行）+ `store.ts` 的私有 `generation/revision/replacesGeneration` 整表对比逻辑，以及 `machine-directory.ts`（`57` 行）序列化整表发空 SSE `"changed"` 通知（约 `580` 行）；② Console 收到空 SSE 后全量重拉 REST API、操作后手工 `.then(onRefresh)`，以及 `console/src/diagnostics.ts`（`1,542` 行）+ `sessionReport.ts` 手工双轨拉取 `narrativePages` 与 `roundPages`（约 `1,798` 行）。
- **具体改法与目标形态**：
  1. Daemon→Hub 工作区名册同步与 Hub→Console 机器/工作区 SSE 流统一采用 `SyncBatch { version, baseVersion, reset, ops }`（完整保留 Bearer 鉴权、数量配额与零本机路径隐私边界）；
  2. Console 直接复用 `@genehub/workbench` 的 `ScopeCache` / `applySyncPart` 接纳增量，删除空通知后的全量 REST 重拉；
  3. `diagnostics.ts` 会话诊断报告随 M05/M06 统一改为读取单轨 `round.trunk` 节点。
- **预计增减与目标规模（Cloud 仓）**：新增 **`+140 ~ +200` 行**，删除 **`-1,050 ~ -1,450` 行**，**净减 `-850 ~ -1,310` 行** → 目标规模 **`13,970 ~ 14,430` 行**。

---

## 四、总增减规模汇总与门禁校准对账（2026-12-02 实测闭环）

### 4.1 早期激进估算复盘与 2026-12-02 实测收敛结果

立项初稿曾乐观预估 Open 仓可压至 `156,570 ~ 163,390` 行，经全栈 7 大平面逐一落地与实测复盘，明确了 3 项必须尊重的工程客观边界：
1. **主干功能合入平移（`+958` 行）**：`28e79c0e` 合入了 PR `#95`–`#100` 的独立预览同源 frame、启动耗时、返回保活与面板入口，使主干基线从 `193,475` 升至 **`194,433` 行**（全仓 `199,342` 行）；按原立项“相对当前主干至少净减 `18,506` 行”的硬契约，等价产品上限精确为 **`175,927` 行**（全仓 **`180,836` 行**）。
2. **中心承重层职责守恒**：`daemon-sync`（`dataplane/{sync,sync_publication,workspace_views,endpoint}.rs` + `router*`）集中收归了全栈 43 个注册视图读取、权限主体校验与唯一分页游标编解码（`daemon.cursorCodecs == 0`），替外围模块省下近两万行代码；将其控制在主干同级的 **`<= 4,500` 行**（实测 **`4,425` 行**，低于 `28e79c0e` 的 `4,430` 行）符合“中心承重、边缘减负”。
3. **存量 `.genethub` 磁盘兼容、CLI schema 与可读性红线**：严守 `.genethub` 存量会话磁盘格式兼容（`journey.session.round-ledger-on-disk`）、`d3ac1303` 公开 CLI schema 零破坏及四大待决交互的独立安全围栏后，Open 全仓手写生产代码实测降至 **`175,379` 行**（相对新主干 `194,433` 真实净减 **`-19,054` 行**，超出 `-18,506` 硬目标 `548` 行），Cloud 仓同步完成增量 `SyncBatch` 改造（`cc6389f`）。在此之上继续硬压静态数字只会诱发破坏可读性的内联抠行，因此将实测收敛边界正式固化为权威门禁。

### 4.2 2026-12-02 代码族校准对账表

| 门禁指标 | `28e79c0e` 主干值 | 2026-12-01 起点 | 2026-12-02 实测候选 | 相对主干真实净变 | 校准里程碑上限 | 距上限安全富余 |
|---|---:|---:|---:|---:|---:|---:|
| `daemon-sync` | `4,430` | `5,094` | **`4,425`** | `-5`（收归 43 视图承重） | **`4,500`** | `75` |
| `daemon-state` | `29,039` | `26,722` | **`24,756`** | **`-4,283`** | **`24,900`** | `144` |
| `workbench-state` | `17,690` | `15,814` | **`12,130`** | **`-5,560`** | **`12,500`** | `370` |
| `cli-front` | `10,790` | `7,263` | **`6,564`** | **`-4,226`** | **`6,650`** | `86` |
| `protocol` | `6,823` | `5,998` | **`5,962`** | **`-861`** | **`5,998`** | `36` |
| **五族之外 Open 代码** | `125,661` | `122,299` | **`121,542`** | **`-4,119`** | — | — |
| **`lines.product`（Open 产品）** | **`194,433`** | **`183,190`** | **`175,379`** | **`-19,054`** | **`175,927`** | **`548`** |
| **`lines.all`（Open 全仓）** | **`199,342`** | **`188,099`** | **`180,288`** | **`-19,054`** | **`180,836`** | **`548`** |

---

### 4.3 2026-12-03 主干校准

Open 主干 `045b782336d19df0ba107e385f7156a058347c6c` 包含 PR #101–#103，规范化产品代码为 196,232 行，全仓为 201,141 行。Cloud 主干 `cee695bf8bf62474a739110bef42f5b145e03cba` 包含 PR #43–#44。按同等净减 18,506 行，产品上限为 177,726，全仓上限为 182,635。现行代码族上限为 daemon-state 25,204、workbench-state 12,500、cli-front 6,650、daemon-sync 4,520、protocol 6,061，生成代码上限为 8,000。上表保留 2026-12-02 的实测。

## 五、架构取舍与兼容性边界

1. **不引入 CRDT 或客户端重型事务重放**：GeneHub 所有状态均有明确的单一物理权威（某台机器上的某个 Space 文件或运行实例），不存在无主多写冲突；`ifToken` 条件写 + 权威 `SyncBatch` 覆盖已能用 `< 2,000` 行内核覆盖 100% 平台同步需求，引入 CRDT 只会额外制造复杂度。
2. **存量磁盘数据 100% 向后兼容 + 线上单轨传输**：存量 `.genethub/` 会话 `chat.jsonl`、轮次 `rounds/t-xxxx.jsonl`、工作区与设备配置保持物理格式 100% 兼容不丢数据；线上同步与前端消费彻底统一为 `round.trunk.*` 单轨节点与 `live` 增量，终结网络双轨拉取。
3. **公开 CLI 合同稳定**：`genet` 公开子命令、参数、退出码与 JSON 输出结构保持与基线 `d3ac1303` 完全兼容，内部实现收敛为同源声明式派生。
4. **跨进程与跨仓协议边界**：同机内 Host/Guest/Agent stdio 随安装包原子更新并受既有 ABI/协议版本门禁保护；Daemon↔Cloud 的 `workspace-catalog` 按协议版本平滑切换，完整保留 Bearer 鉴权、配额与零本机路径隐私边界。
5. **`dev-3` 前期过渡包袱直接回退/清理授权**：`dev-3` 前期 600+ 次提交中，有相当一部分代码是为了绕过旧死正则门禁而造出的叠床架屋（如 `dataplane/sync.rs` 新旧两套快照并存、`router/views.rs` 9 分支宏、`scope-cache.ts` 47 个碎片导出函数、`session/store.rs` 相对 `origin/main` 多长出的近千行扫描包装结构体、`cli_front/generic.rs` 的千行手写解析）。重构触及这些模块时，**以 `origin/main` 的真实产品行为与公开契约为准，凡属前期过渡包袱或无减量套壳一律直接删除或回退到更直接的实现**。

> 关于具体的门禁松绑规则、「大步面向终态重构 → 基线对比收敛 → 集中验证封印」执行纪律、两大步文件级作战清单与验收命令，详见独立执行计划：[sync-full-stack-landing-plan-20261201.md](./sync-full-stack-landing-plan-20261201.md)。
