# 同步框架开发引导

本文用于新增状态视图、动作或 CLI 命令。配套文档说明协议语义和命令形态。 [同步内核 v9](proposals/sync-kernel-v9-20261115.md) · [CLI 通用客户端](proposals/cli-generic-client-20261124.md)

## 1. 对象和注册

对象字段在 Rust 定义，TS 类型由 ts-rs 导出。`packages/proto/src/registry.rs` 的 `native_sync_views!` 注册查询类型、数据源、对象键及可选的失效源。`native_sync_actions!` 注册动作参数、处理器、回执字段，以及是否接收条件版本。Daemon 与 CLI 读取这两处的注册信息，工作台使用生成的范围键。

## 2. 新增一个状态视图

1. 复用已有协议类型，或在 `packages/proto` 定义对象并派生序列化和 TS 类型。
2. 在 `native_sync_views!` 放一条范围声明。查询类型为 `()` 时接受空查询。数组可以申报主键路径，框架按键传输对象并保留数组顺序。只有需要独立数据通道的大体积范围才启用 bulk。
3. 在 `apps/daemon/src/router/views.rs` 实现类型化的读取函数，参数为共享状态、已解析的连接主体和原生查询。按连接主体做视图需要的权限和归属检查。
4. 工作台一次读取使用 `client.readObject<T>(scope, query)`。需要监听的组件订阅已注册的观察范围，使用 `client.observeObject<T>(scope, listener, { query, onError })`。组件卸载时释放订阅。
5. 验收数据源的范围边界。可观察视图还应验证变化、删除和断线后的恢复。

### 观察与失效

机器级观察范围注册 `NativeWatch` 和对应的 `Projection` 字段。按会话观察时注册 `SessionWatch` 与会话投影种类，查询带 `sessionId`。写入提交后调用该投影的 `invalidate()`。领域中的进程或文件监听按实际订阅启停。Daemon 重查该范围的当前值，框架传输差异，恢复时仍以数据源为准。

## 3. 新增一个持久动作

1. 在 `native_sync_actions!` 注册参数类型、处理器和回执字段。框架从场景已有的 `sessionId` 或 `workspaceId` 等字段计算目标对象键，并验证外层 `key` 相符。
2. 在原锁或事务内核对当前事实和条件版本，再一起保存写入与回执。需要条件版本时由注册声明启用，`Call.ifToken` 进入处理器时恢复为 `expectedRevision`。动作的持久 ID 对应线上 `Call.opId`。
3. 调用方通过已注册视图读取结果。对持久回执验证提交后断线、同 ID 重试、同 ID 改参数和查询未知回执。使用条件写的动作还要验证两个并发写入只有一个获准提交。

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

指标降下来后，运行 `python3 scripts/sync-simplicity-gate.py ratchet` 把上限压到新值，并把预算文件和代码放进同一提交。上限只降不升。提交前暂存完整候选，然后依次运行 `python3 scripts/sync-simplicity-gate.test.py` 和 `python3 scripts/sync-simplicity-gate.py check --rev INDEX --verify-adopted`。两条命令都通过后才能提交。门禁失败时，下一个提交只能用于恢复门禁。

## 6. 评审问题

评审一次同步相关改动时，问这四个问题，每个都要能指向 diff：

1. 这个对象的结构在哪里定义？是否只有一处？
2. 新增视图或动作改了几个文件？除了对象、注册、数据源/处理器、测试之外还改了什么，为什么框架没覆盖？
3. 删掉了什么旧特例？预算是否随之下调？
4. 断线、删除、丢回执三种情况由谁处理？答案应是“框架”，业务代码只提供事实。
