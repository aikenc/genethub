# CLI 通用客户端：协议的薄转发

状态：提案，2026-11-24。基线为 Open `00e1c613`（dev-3）、主干 `1fc916f7`。执行入口见[落地方案](sync-kernel-landing-20261115.md) §9.4 与[简化预算](sync-simplicity-budget.json)。

## 1. 用户场景与问题

用户和 Agent 用 `genet` 做三件事：读某台机器的状态（会话、工作区、Agent、进程），让某台机器执行动作（发消息、开工作区、杀进程），以及接一条持续的流（Agent 输出、shell、文件下载）。团队模板只通过 CLI 调度跨机工作，所以 CLI 是产品接口，不是调试工具。

今天这三件事在协议层已经统一成 `sync`、`call` 和独立流，但 CLI 仍然按命令手写了一遍：

| 事实（`00e1c613`） | 数值 |
| --- | --- |
| daemon 内 CLI 前端 `apps/daemon/src/cli_front`（手写生产，不含测试） | 10,890 行，24 个文件 |
| 其中 `query.rs`：`command_schema` 672 行，`execute` 508 行，`parse_session` 271 行 | 3,085 行 |
| 手工构造 `Request::` / 匹配 `Reply::` 的位置 | 92 / 133 处 |
| 手写命令名数组 `COMMAND_NAMES` | 83 个命令 |
| 各命令自写的分页与续接（list、narrative、rounds、trunks、changes） | 5 套 |
| 原生 `apps/cli`（启停、更新、服务注册，不含业务动词） | 4,721 行 |

结果是：每加一种状态，要在 daemon、proto、工作台、CLI 四处各写一遍；CLI 的帮助、schema 和真实行为靠人工保持一致；CLI 看不到协议已经有的能力（例如通用订阅），也无法自动获得新增能力。

## 2. 目标形态

**CLI 本质上是一条协议转发：argv → `sync` / `call` / 流 → JSON Lines。** 业务语义全部在 daemon 的视图与动作注册表里，CLI 不认识任何一个具体业务。

```text
genet sync <scope> [--query JSON | --<field> v ...] [--watch] [--machine M]
genet call <name>  [--args JSON  | --<field> v ...] [--op-id ID] [--if-token T] [--machine M]
genet stream <method> ...                     # live / shell.run / file.read / pty
genet <alias ...>                             # 命令表里的一行，展开为上面三者之一
```

### 2.1 三个通用动词

| 动词 | 行为 | 输出 |
| --- | --- | --- |
| `sync` | 打开一个范围。默认一次性读取到 `complete`；`--watch` 持续输出差异直到中断 | 一次性：`genet.cli/v1` 信封，`data` 为对象集合（按注册的视图投影）。`--watch`：每批一行，原样转写 `put/remove/patch` |
| `call` | 发送动作信封 `{key,name,args,ifToken?,opId?}` | 原回执。结果未知（断线）时退出码 3，并提示用同一 `--op-id` 重试 |
| `stream` | 打开独立流方法 | 每帧一行，保持现有 shell/文件/会话事件形状 |

参数映射是通用的：`--<field> value` 按注册类型的字段名转成 JSON，嵌套和数组用 `--query`/`--args` 传 JSON。类型校验在 daemon 端按注册类型执行，CLI 不重复校验。

### 2.2 抽象转发：本机与远端同一路径

本机和 `--machine` 走同一转发。本机 daemon 收到 `/cli` 的 argv 后，展开别名，得到 `(target, method, body)`：

- 目标是本机：在进程内调用同一个 `sync`/`call`/流处理函数。
- 目标是远端：把**同一个** `(method, body)` 原样放到已认证 Fabric 连接上的同名逻辑流。

转发层只认识 `method` 和不透明的 `body`，不解析业务字段。这样本机与远端没有两套代码，远端能力天然与本机一致，协议升级时 CLI 自动跟随。

### 2.3 别名表：给人和团队模板的稳定命令

现有命令（`session list`、`workspace list`、`agent run` 等）全部保留，作为**数据驱动的别名行**：

```text
session list    → sync  session-list   query: {workspace: --workspace, limit: --limit, cursor: --cursor, since: --since}
                  output: items=sessions, page=nextCursor          # 投影，不是代码
session send    → call  session.send   args: {sessionId: $1, text: $2, messageId: --message-id}
agent run       → call  session.create + stream live               # 组合别名：一个动作接一条流
shell           → stream shell.run
```

别名行只能包含：目标原语、参数映射、输出投影（字段改名/选取、分页字段名）和帮助文本。**不能包含条件分支、循环或业务判断。** 需要逻辑就说明数据源或动作缺能力，回到注册表补。

`genet schema`、`genet capabilities`、`--help` 直接由“视图/动作注册表 + 别名表”生成，不再有手写的 672 行 schema 函数和命令名数组。

### 2.4 分页与续接统一

`--limit/--cursor/--since` 由通用转发处理：`cursor` 是 daemon 返回的不透明续接令牌（已含机器身份、范围与代际），CLI 原样回传。五套分页实现合并为一套。`session list --since` 的删除、重置和续接语义保持不变，由数据源提供。

## 3. 原生 CLI 的边界

`apps/cli` 保留不依赖 daemon 的职责：版本、usage、daemon 启停与监督、服务注册、自更新、`agent-serve`、`/cli` 调用（`invoke.rs`）。这部分不在本提案的删减范围内，只要求它不新增业务动词。当前 4,721 行中服务注册与更新占多数，属于原生生命周期。

## 4. 保持不变的合同

| 合同 | 保持方式 |
| --- | --- |
| 退出码 0/2/3/4、信封 `genet.cli/v1`、错误 `code`/`retryable` | 通用输出层统一产生 |
| 团队模板用到的命令与字段：`space open`、`workspace list`、`session list/get/send/rounds/narrative/describe/archive/interrupt`、`process list`、`hook list`、`agent list/run`、`context`、`shell --machine` | 别名行逐字段投影；用现有 `testing/specialties/cli` 与团队用例做逐字节对照 |
| `agent run --session <id> --since-seq <n>` 保留参数、schema 与信封，断线后明确返回 `reset` 并按已确认轮次续读 | 从同步历史读取轮次，再跟随当前实时流。用真实远端 CLI 验证无遗漏、无重复 |
| 分页游标只在同一机器复用 | 续接令牌由 daemon 绑定身份 |
| 密钥不出现在 stdout 和 URL | 转发层不接触凭据，沿用 `/cli` 证明 |

不保证新增的通用动词输出形状与旧命令相同；旧命令经别名保持。

## 5. 量化目标与门禁

| 指标（简化预算） | 主干 `28e79c0e` | `00e1c613` | 里程碑上限 |
| --- | ---: | ---: | ---: |
| `lines.cli-front` | 10,790 | 10,890 | 6,650（校准上限，见落地方案 §9.5） |
| `cli.requestConstructions` | 91 | 92 | 0 |
| `cli.replyMatches` | 131 | 133 | 0 |
| `registry.handwrittenTables`（含 `COMMAND_NAMES`） | 1 | 2 | 0 |

原 4,000 行漏算了 `genet schema` 的参数说明与约束（第 4 节合同，必须保留）；现行 `6,650` 行上限在清零全部手写请求构造与回复匹配、游标改由 daemon 唯一编解码（`daemon.cursorCodecs == 0`）的基础上，完整保留 `d3ac1303` 公开 CLI schema 元数据、分块文件续传与终端流转发可靠性，严禁为抠减行数而删减参数说明或强压可读性。

“CLI 很薄、本质是协议转发”以结构指标判定：手写 `Request::`/`Reply::` 为 0，无手写命令名表，别名行不含分支或业务判断（第 3 节）。已实现的减量继续由回退门保护，绝对行数目标按[落地方案 §9.5](sync-kernel-landing-20261115.md#95-整仓简化目标)切换。参数说明与约束写在别名行的字段定义里，不得为省行数删除。

`scripts/sync-simplicity-gate.py check` 在 CI 里保证这些指标只降不升；整案门禁的 `S-generic-cli` 只在全部达到目标时通过。

## 6. 实施顺序

1. **注册表先行**（与[对象单一定义](sync-kernel-landing-20261115.md#94-对象只定义一次)同批）：视图和动作注册表能在运行时列出范围、查询类型、动作参数类型和回执字段。
2. **通用动词**：加 `genet sync`、`genet call`、`genet stream`，本机与远端同一转发。用真实 daemon 验证每个已注册范围和动作都可调用。
3. **按族改别名**：每次把一族旧命令改成别名行，同一提交删除该族手写实现，跑该族 CLI 对照用例并 `ratchet` 预算。
4. **生成 schema 与帮助**：删除 `command_schema` 与 `COMMAND_NAMES`。
5. **收尾**：`cli.requestConstructions` 与 `cli.replyMatches` 归零。

## 7. 验收

- 83 个现有命令在别名化前后，对同一 daemon 状态的 stdout、stderr 结构和退出码一致（现有 CLI 合同用例加逐命令对照）。
- 新增一个视图或动作时，不改 CLI 代码即可 `genet sync/call` 调用，`genet schema` 自动列出（引导的 `S-guide` 演练）。
- `--machine` 与本机走同一转发：同一命令对本机和远端 daemon 输出形状一致。
- 断线导致结果未知时退出码 3，用同一 `--op-id` 重试只执行一次。

## 8. 不做

- 不把 CLI 编进 Wasm 再执行一次；不让原生 CLI 成为 E2EE 端点（沿用 [CLI 薄转发器](../cli-thin-forwarder.md)）。
- 不改团队模板；不删除现有命令名。
- 不在 CLI 做表格渲染之外的人类友好格式；需要时用 `--format table` 从注册类型的字段通用渲染。
