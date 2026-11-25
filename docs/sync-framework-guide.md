# 同步框架开发引导

本文用于新增状态视图、动作或 CLI 命令，把现有模块整族收进框架（第 7 节），以及状态模型的硬性规则（第 8 节）。配套文档说明协议语义和命令形态。 [同步内核 v9](proposals/sync-kernel-v9-20261115.md) · [CLI 通用客户端](proposals/cli-generic-client-20261124.md)

## 1. 对象和注册

对象字段在 Rust 定义，TS 类型由 ts-rs 导出。`packages/proto/src/registry.rs` 的 `native_sync_views!` 注册查询类型、数据源、对象键及可选的失效源。`native_sync_actions!` 注册动作参数、处理器、回执字段，以及是否接收条件版本。Daemon 与 CLI 读取这两处的注册信息，工作台使用生成的范围键和动作类型。

**只有这两处入口。** 不得新增 `Request`/`Reply` 枚举变体，不得在 `router.rs` 写分派分支，不得在工作台写 `{type, payload}` 请求。门禁 `protocol.requestNames`、`protocol.replyVariants`、`workbench.requestLiterals` 的完成目标都是 0，上限只降不升。

## 2. 新增一个状态视图

1. 复用已有协议类型，或在 `packages/proto` 定义对象并派生序列化和 TS 类型。
2. 在 `native_sync_views!` 放一条范围声明。查询类型为 `()` 时接受空查询。数组可以申报主键路径，框架按键传输对象并保留数组顺序。只有需要独立数据通道的大体积范围才启用 bulk。
3. 在 `apps/daemon/src/router/views.rs` 实现类型化的读取函数，参数为共享状态、已解析的连接主体和原生查询。按连接主体做视图需要的权限和归属检查。
4. 工作台组件只用 `useScope(scope, query)` 读取，它是规范化对象缓存上的选择器，负责订阅、断线恢复和卸载释放。非组件代码（store 动作、工具函数）一次性读取用 `client.readScope(scope, query)`，按注册的对象键返回数据。组合范围返回对象集合。类型由注册表生成。组件不得直接调用 `client`，不得为某个范围另写缓存、轮询或合并逻辑。
5. 验收数据源的范围边界。可观察视图还应验证变化、删除和断线后的恢复。

### 观察与失效

机器级观察范围注册 `NativeWatch` 和对应的 `Projection` 字段。按会话观察时注册 `SessionWatch` 与会话投影种类，查询带 `sessionId`。写入提交后调用该投影的 `invalidate()`。领域中的进程或文件监听按实际订阅启停。Daemon 重查该范围的当前值，框架传输差异，恢复时仍以数据源为准。

## 3. 新增一个持久动作

1. 在 `native_sync_actions!` 注册参数类型、处理器和回执字段。框架从场景已有的 `sessionId` 或 `workspaceId` 等字段计算目标对象键，并验证外层 `key` 相符。
2. 在原锁或事务内核对当前事实和条件版本，再一起保存写入与回执。需要条件版本时由注册声明启用，`Call.ifToken` 进入处理器时恢复为 `expectedRevision`。动作的持久 ID 对应线上 `Call.opId`。
3. 工作台用 `useAction(name)` 调用，非组件代码用 `act(name, args)`；参数和结果类型由注册派生。调用方通过已注册视图读取结果，不在本地合并回复。对持久回执验证提交后断线、同 ID 重试、同 ID 改参数和查询未知回执。使用条件写的动作还要验证两个并发写入只有一个获准提交。

现有演练把 `session.create` 接入动作注册，并通过查询视图 `session.creationReceipt` 取回原结果。提交 `6589f1c5` 新增的范围和动作复用同一组创建参数，测试制造提交成功后的连接中断，随后核对原会话、拒绝更改参数，以及重试不产生第二条会话。验收器 `S-guide` 同时核对演练结果和提交的文件范围。[演练用例](../testing/specialties/daemon/state-machine-depth.specialty.ts)

## 4. CLI

CLI 是协议的通用客户端，详见[提案](proposals/cli-generic-client-20261124.md)。开发时只有两件事：

- 新状态和动作**自动**获得 `genet sync <scope>` 与 `genet call <name>`，无需写代码。
- 给人或团队模板用的稳定命令（如 `session list`）是命令表里的**别名行**：命令名 → 范围或动作、参数映射、输出投影。别名行不含逻辑；需要逻辑说明数据源或动作缺能力，回到第 2、3 节补。

## 5. 门禁失败时怎么办

`python3 scripts/sync-simplicity-gate.py check` 失败时，报告会列出超限的指标。对照下表处理，**不要**提高预算、加例外或把逻辑挪到不计数的位置（脚本、生成器输入、测试辅助）。

| 指标 | 含义 | 正确的修法 |
| --- | --- | --- |
| `lines.*` | 某层手写代码变多 | 找出本次新增代码在复刻框架的哪一部分（缓存、刷新、分页、恢复、格式化），改用框架能力；同时删掉一处旧特例来抵消 |
| `lines.all` | 产品目录外的工具变多 | 生成器只能把注册表变成代码，不能承载业务判断；业务判断回到数据源或处理器 |
| `lines.generated` | 生成代码超过上限 | 检查是否生成了每对象一份的样板；生成器应输出表和类型，不输出逐对象函数 |
| `protocol.requestNames` / `protocol.callNames` | 协议名变多 | 状态读取改为注册视图；同一事务的多个动作合并为一个 |
| `protocol.replyVariants` | 回复包装变多 | 状态读取直接返回对象集合，不为每族定义回复变体 |
| `registry.handwrittenTables` | 手写路由表或命令名表 | 从注册表生成，或直接在运行时读注册表 |
| `registry.scopeDispatchArms` | `sync` 入口按范围名分支 | 把该范围注册到视图表；特殊需求（授权、按需观察）做成注册属性 |
| `cli.requestConstructions` / `cli.replyMatches` | CLI 手工拼请求或拆回复 | 改成命令表别名，走通用转发和通用输出投影 |
| `workbench.scopeWrappers` | 工作台按范围写包装 | 组件直接 `useScope`；需要的派生值写成纯函数选择器 |
| `workbench.stateTimers` | 工作台周期刷新状态 | 订阅范围；源端变化由失效驱动 |
| `protocol.requestNames` / `protocol.replyVariants` | 还有手写 `Request`/`Reply` 变体 | 把该动作搬进 `native_sync_actions!`，同一提交删除枚举变体、`router.rs` 分支、工作台和 CLI 的调用包装 |
| `workbench.requestLiterals` | 工作台还在写 `{type: <Request>, payload}` | 改用 `useAction`/`act`；该动作还没注册就先注册（上一行） |
| `daemon.cursorCodecs` | 框架外定义了游标类型或编解码 | 分页交给范围的 `page` 查询，游标由 `dataplane/sync*` 生成；CLI 原样回传 |
| `protocol.entryPoints` | 命名入口（范围 + 动作）变多 | 同一事务的动作合并；同一对象的不同读法改为同一范围的查询参数 |
| `arch.forbiddenSymbols` | 专用目录或时间线重放的名字还在 | 按第 8 节把该路径改到通用存储、视图或轮次节点上，删除旧名字所在的代码；不得改名 |
| `arch.forbiddenFiles` | 须删除的专用文件还在 | 文件里的能力并入通用存储或对象缓存后删除整个文件 |
| `daemon.stateBroadcasts` | daemon 状态族自建 `broadcast` 通道 | 状态变化改由对象存储的变化流发布；执行控制信号（取消、终止）用该资源自己的 `watch`，不得用广播扇出状态 |
| 焦点规则 | 本提交改了产品代码，但焦点指标没有一个下降 | 见第 9 节 |
| `arch.clientDataMethods` | `Client` 还有专用数据方法 | 读改 `readScope`/`watchScope`，写改 `act`，字节流改 `stream(kind, …)`，然后删除该方法 |

每个提交都必须运行 `python3 scripts/sync-simplicity-gate.py ratchet`，把上限压到实测值，预算文件与代码放进同一提交；`check` 发现任何上限高于实测值即失败（不留回涨余地）。提交前写好提交信息到文件，暂存完整候选，然后依次运行 `python3 scripts/sync-simplicity-gate.test.py` 和 `python3 scripts/sync-simplicity-gate.py check --rev INDEX --verify-adopted --message-file <提交信息>`。两条命令都通过后才能提交。门禁失败时，下一个提交只能用于恢复门禁。

## 6. 评审问题

评审一次同步相关改动时，问这五个问题，每个都要能指向 diff：

1. 这个对象的结构在哪里定义？是否只有一处？
2. 新增视图或动作改了几个文件？除了对象、注册、数据源/处理器、测试之外还改了什么，为什么框架没覆盖？
3. 删掉了什么旧特例？预算是否随之下调？
4. 断线、删除、丢回执三种情况由谁处理？答案应是“框架”，业务代码只提供事实。
5. 本次改动是否新增了 `Request`/`Reply` 变体、`{type, payload}` 字面量、自定义游标、广播通道或缓存？有就退回。

## 7. 把现有模块整族收进框架

迁移一族（例如设备、服务商、会话目录）就是让该族只剩“事实”，其余全部交给框架。按下列顺序，在**同一提交**内完成并删除旧路径：

1. **对象。** 在 `packages/proto` 定义该族线上对象一次，申报主键。
2. **读取。** 在 `native_sync_views!` 注册范围；`router/views.rs` 写一个 `source` 读取函数，只读取持久事实或运行事实。列表、分页、按对象差异由框架处理。
3. **动作。** 该族所有写操作在 `native_sync_actions!` 注册；处理器在原锁或事务内校验、写入持久事实和回执，然后调用该范围的 `invalidate()`。删除对应的 `Request`/`Reply` 变体和 `router.rs` 分支。
4. **删除该族自带的机制。** 下面这些在框架里已有一份，该族的副本全部删掉：
   - 变化通知：自建的 `broadcast`/`watch` 通道、“changed”事件、指纹广播；
   - 列表与分页：`list_*`/`page_*` 函数、游标结构体与编解码、`nextCursor` 拼装；
   - 快照与追赶：断线后的补发、全量重拉、增量合并；
   - 前端：`store.ts` 里该族的切片、回复合并、写后重读、手写缓存与重试。
5. **前端与 CLI。** 组件改用 `useScope`/`useAction`；CLI 稳定命令改为别名行。
6. **测试。** 用例经 `testing/framework` 的 `readObject`/`act` 适配层断言用户可见结果，不断言线上类型名。删除用例时写 `Test-Replaced:`。
7. **门禁。** 暂存后运行 `sync-simplicity-gate.test.py` 与 `check --rev INDEX --verify-adopted`，再 `ratchet`。

**什么是业务行为（保留）：** 参数和权限校验、持久事实的格式与写入、执行副作用（启动会话、运行 hook、调用 Agent）、条件版本对应的业务并发保护、持久请求 ID 与执行围栏。**什么不是（删除）：** 变化通知、列表、分页、游标、快照、断线追赶、读取重试、缓存、回复合并、写后重读。删除清单或评审把后一类划为“必须保留”时，按本节退回。

**禁止的做法：** 只在旧实现外面包一层注册（旧 `Request` 和处理逻辑仍在）；把逻辑挪进生成器输入、脚本或测试辅助以躲避计数；为凑行数删除业务行为或 `schema` 合同；先提交新路径、旧路径留到以后再删。

## 8. 状态模型（v9 §3.1）

**规则。**
1. **状态只有一个持有者。** daemon 的状态都放在 `dataplane/` 的通用对象存储里，由存储负责版本、事务写、变化流、列表、分页、游标、快照和恢复。业务模块不得自己维护内存索引、目录投影、变化广播（`broadcast`/`watch`/`Notify` 用于状态发布）、分页或游标。持久化仍写现有文件格式，存储只是这些文件前面唯一的一层。
2. **视图而不是专用协议。** 会话目录、项目列表、设备列表都是存储上的视图；过滤、排序、分页是查询参数。`dataplane/sync*.rs` 不得出现按范围命名的 `handle_*`。
3. **时间线是节点。** 封存的轮次和条目作为不可变对象走同步；`live` 只发正在生成那一条的增量；缺口或断线时重读节点，不做序号重放。
4. **工作台只有一个缓存。** 缓存按来源、范围和键存放对象，组件通过 `useScope` 选择；`store.ts` 只放界面状态。`Client` 的数据入口只有 `readScope`、`watchScope`、`act`、`stream`。
5. **恢复只有一种：** 快照加版本核对。

**迁移会话目录或时间线时，同一提交内完成：** 存储上建立视图或节点 → 工作台改用缓存与 `useScope` → CLI 别名改指新视图 → 删除第 9.7 节列出的全部专用名字和文件 → 用现有目录、时间线和 CLI 用例证明用户可见行为不变 → 运行门禁。

**退回条件。** 出现以下任何一项，评审直接退回：
- 把 `arch.forbiddenSymbols` 列出的名字改个名继续使用；
- 新建第二个对象存储、第二套缓存或第二种恢复手段；
- 在 `Client` 上增加数据方法，或让 `call()` 继续接收旧请求形状；
- 为保留专用路径，把它描述成“业务行为”或“性能优化”而不附实测数据。

## 9. 焦点规则（daemon 状态模型完成前有效）

在 `lines.daemon-state`、`daemon.stateBroadcasts`、`arch.forbiddenSymbols`、`arch.forbiddenFiles`、`arch.clientDataMethods` 全部达到目标之前，`check` 对每个提交执行：

1. 这五项任何一项比父提交高，失败。
2. 提交改动了产品代码（`apps/`、`packages/`、`wit/`），但五项没有一项比父提交低，失败。只改测试、文档或脚本的提交不受此条约束。
3. 唯一例外：提交信息带 `Focus-Exempt: <具体原因>`，且产品代码净增不超过 20 行。仅用于修复用户可见故障或门禁本身，不得用于继续迁移其他族。

含义：daemon 状态层（会话存储、会话管理器、工作区、设备、hooks）和时间线是当前唯一的工作面。工作台和 CLI 的配套改动要与 daemon 改动放在同一提交里。
